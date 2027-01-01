//! 验证中继按需探测已登记的实例，探测不产生或核销业务委托

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use gateway_admin::{model::system::RelayProbeFailure as Failure, ports::system::RelayProbe};
use gateway_core::upstream::SocketDirectory;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use super::{
    ADVERTISE, BIND, CHILD_PROCESS_ENV, CountingOwner, MODE, TLS_DIR, TestDirectory,
    assert_child_succeeded, bind, child_command, unused_port,
};

const A: &str = "11111111-1111-4111-8111-111111111111";
const B: &str = "22222222-2222-4222-8222-222222222222";

fn mesh_child(test: &str) -> bool {
    if std::env::var(CHILD_PROCESS_ENV).as_deref() == Ok(test) {
        return true;
    }
    let output = child_command(test)
        .env_remove(ADVERTISE)
        .env_remove(TLS_DIR)
        .env(MODE, "mesh")
        .env(BIND, format!("127.0.0.1:{}", unused_port()))
        .output()
        .expect("run mesh child");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(test),
        "mesh child did not run"
    );
    assert_child_succeeded(output);
    false
}

#[tokio::test]
async fn mesh_probes_both_directions_without_delegation_and_rechecks_registration() {
    if !mesh_child(
        "socket_relay::probe::mesh_probes_both_directions_without_delegation_and_rechecks_registration",
    ) {
        return;
    }
    let directory = Arc::new(TestDirectory::default());
    let a = bind(A, &directory).await.unwrap();
    let b = bind(B, &directory).await.unwrap();
    let owner = Arc::new(CountingOwner::new());
    a.clone().serve(owner.clone());
    b.clone().serve(owner.clone());
    let address = directory.gateway_address(B).await.unwrap();
    a.probe(B).await.unwrap();
    b.probe(A).await.unwrap();

    directory.set_gateway_address(B, None).await.unwrap();
    assert_eq!(a.probe(B).await, Err(Failure::TargetUnavailable));
    assert_eq!(b.probe(A).await, Err(Failure::SourceUnavailable));
    // 旧地址被其他进程接管，不能把该进程的应答当作原实例
    let other = uuid::Uuid::new_v4().to_string();
    bind(&other, &directory).await.unwrap().serve(owner.clone());
    directory
        .set_gateway_address(B, directory.gateway_address(&other).await)
        .await
        .unwrap();
    assert_eq!(a.probe(B).await, Err(Failure::Exchange));
    directory
        .set_gateway_address(B, Some(address))
        .await
        .unwrap();
    a.probe(B).await.unwrap();
    assert_eq!(directory.authorizations.load(Ordering::Relaxed), 0);
    assert_eq!(directory.redemptions.load(Ordering::Relaxed), 0);
    assert_eq!(owner.executions.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn mesh_rejects_unregistered_sources_and_other_deployments() {
    if !mesh_child("socket_relay::probe::mesh_rejects_unregistered_sources_and_other_deployments") {
        return;
    }
    let directory = Arc::new(TestDirectory::default());
    let b = bind(B, &directory).await.unwrap();
    let owner = Arc::new(CountingOwner::new());
    b.serve(owner.clone());
    let address = directory.gateway_address(B).await.unwrap();
    for cluster in ["cluster-1", "other"] {
        if cluster == "other" {
            directory
                .set_gateway_address(A, Some(([127, 0, 0, 1], unused_port()).into()))
                .await
                .unwrap();
        }
        let mut stream = TcpStream::connect(address).await.unwrap();
        let frame = format!(
            "CPR-RELAY-MESH-HEALTH-v1 {cluster} {A} {B} {}",
            uuid::Uuid::new_v4()
        );
        stream
            .write_u32(frame.len().try_into().unwrap())
            .await
            .unwrap();
        stream.write_all(frame.as_bytes()).await.unwrap();
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
    assert_eq!(directory.redemptions.load(Ordering::Relaxed), 0);
    assert_eq!(owner.executions.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn mesh_rejects_stale_replies_and_times_out_a_silent_peer() {
    if !mesh_child("socket_relay::probe::mesh_rejects_stale_replies_and_times_out_a_silent_peer") {
        return;
    }
    let directory = Arc::new(TestDirectory::default());
    let a = bind(A, &directory).await.unwrap();
    let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    directory
        .set_gateway_address(B, Some(peer.local_addr().unwrap()))
        .await
        .unwrap();
    let stale = async {
        let (mut stream, _) = peer.accept().await.unwrap();
        let len = stream.read_u32().await.unwrap();
        let mut frame = vec![0; len as usize];
        stream.read_exact(&mut frame).await.unwrap();
        let reply = format!("{} {B}", uuid::Uuid::nil());
        stream
            .write_u32(reply.len().try_into().unwrap())
            .await
            .unwrap();
        stream.write_all(reply.as_bytes()).await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(a.probe(B), stale)
    })
    .await
    .unwrap();
    assert_eq!(result, Err(Failure::Mismatch));
    assert_eq!(a.probe(B).await, Err(Failure::Timeout));
}
