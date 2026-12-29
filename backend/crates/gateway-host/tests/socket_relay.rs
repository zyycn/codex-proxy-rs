//! Gateway 内部中继 TLS 的轮换和无业务探活集成测试

use std::{
    collections::HashMap,
    net::{SocketAddr, TcpListener as StdTcpListener},
    path::Path,
    sync::{Arc, RwLock},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use gateway_core::{
    lifecycle::{CancellationToken, ConnectionDraining, ConnectionGuard, ConnectionLifecycle},
    task::{WorkerContribution, WorkerDaemonContext, WorkerRunnable},
    upstream::{
        ProxySocketBudget, ProxySocketLease, SocketDirectory, SocketLink, SocketOwner,
        SocketRegistration, SocketRelayPort,
    },
};
use gateway_host::{SocketRelay, config::GatewayRelayConfig};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
};

fn test_issuer() -> CertifiedIssuer<'static, KeyPair> {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    CertifiedIssuer::self_signed(params, KeyPair::generate().expect("test CA key"))
        .expect("test CA")
}

fn write_bundle(directory: &Path, issuer: &CertifiedIssuer<'_, KeyPair>, name: &str) {
    write_bundle_with_not_before(directory, issuer, name, None);
}

fn write_bundle_with_not_before(
    directory: &Path,
    issuer: &CertifiedIssuer<'_, KeyPair>,
    name: &str,
    not_before: Option<time::OffsetDateTime>,
) {
    let key = KeyPair::generate().expect("test leaf key");
    let mut params = CertificateParams::new(vec![name.to_owned()]).expect("leaf params");
    if let Some(not_before) = not_before {
        params.not_before = not_before;
    }
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let certificate = params
        .signed_by(&key, issuer)
        .expect("test leaf certificate");
    std::fs::create_dir_all(directory).expect("create certificate directory");
    std::fs::write(directory.join("ca.crt"), issuer.pem()).expect("write test CA");
    std::fs::write(directory.join("tls.crt"), certificate.pem()).expect("write test leaf");
    std::fs::write(directory.join("tls.key"), key.serialize_pem()).expect("write test key");
}

#[derive(Default)]
struct TestDirectory(RwLock<HashMap<String, SocketAddr>>);

struct TestRegistration;
impl SocketRegistration for TestRegistration {
    fn superseded(self: Box<Self>) {}
}

struct TestLease;
#[async_trait]
impl ProxySocketLease for TestLease {
    async fn lost(&self) {}
}

#[async_trait]
impl ProxySocketBudget for TestDirectory {
    async fn acquire_proxy(
        &self,
        _: &str,
        _: usize,
    ) -> std::io::Result<Option<Box<dyn ProxySocketLease>>> {
        Ok(Some(Box::new(TestLease)))
    }
}

#[async_trait]
impl SocketDirectory for TestDirectory {
    async fn set_gateway_address(
        &self,
        instance: &str,
        address: Option<SocketAddr>,
    ) -> std::io::Result<()> {
        let mut addresses = self.0.write().expect("directory lock");
        if let Some(address) = address {
            addresses.insert(instance.to_owned(), address);
        } else {
            addresses.remove(instance);
        }
        Ok(())
    }

    async fn gateway_address(&self, instance: &str) -> Option<SocketAddr> {
        self.0
            .read()
            .expect("directory lock")
            .get(instance)
            .copied()
    }

    async fn publish(&self, _: &str, _: &str) -> std::io::Result<Box<dyn SocketRegistration>> {
        Ok(Box::new(TestRegistration))
    }

    async fn authorize(&self, _: &str, _: &str) -> std::io::Result<()> {
        Ok(())
    }

    async fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> std::io::Result<()> {
        Ok(())
    }
}

struct TestLifecycle(CancellationToken);
struct TestGuard;
impl ConnectionGuard for TestGuard {}
impl ConnectionLifecycle for TestLifecycle {
    fn try_register(&self) -> Result<Box<dyn ConnectionGuard>, ConnectionDraining> {
        Ok(Box::new(TestGuard))
    }

    fn cancellation(&self) -> CancellationToken {
        self.0.clone()
    }

    fn is_draining(&self) -> bool {
        false
    }
}

struct HoldingOwner(tokio::sync::mpsc::UnboundedSender<SocketLink>);
#[async_trait]
impl SocketOwner for HoldingOwner {
    async fn execute(&self, _: String, _: String, _: Bytes, link: SocketLink) {
        let _ = self.0.send(link);
        std::future::pending().await
    }
}

fn free_address() -> SocketAddr {
    let listener = StdTcpListener::bind("127.0.0.1:0").expect("temporary port");
    listener.local_addr().expect("temporary address")
}

fn relay_config(tls_dir: &Path, address: SocketAddr) -> GatewayRelayConfig {
    GatewayRelayConfig::new(
        "synthetic-cluster".to_owned(),
        tls_dir.to_path_buf(),
        address,
        address,
    )
    .expect("valid isolated relay configuration")
}

fn start_heartbeat(
    relay: Arc<SocketRelay>,
) -> (
    CancellationToken,
    WorkerDaemonContext,
    tokio::task::JoinHandle<Result<(), gateway_core::task::WorkerTaskError>>,
) {
    let WorkerContribution::Registration(registration) =
        relay.heartbeat(Vec::new()).expect("heartbeat registration")
    else {
        panic!("heartbeat must register a daemon");
    };
    let WorkerRunnable::Daemon { task, .. } = registration.runnable else {
        panic!("heartbeat must use daemon task");
    };
    let cancellation = CancellationToken::new();
    let context = WorkerDaemonContext::new(cancellation.clone());
    let run_context = context.clone();
    let task = tokio::spawn(async move { task.run(run_context).await });
    (cancellation, context, task)
}

async fn wait_for_cycle(context: &WorkerDaemonContext, completed: u64) {
    tokio::time::timeout(Duration::from_secs(8), async {
        while context.completed_cycles() < completed {
            context.progress_since(context.completed_cycles()).await;
        }
    })
    .await
    .expect("relay heartbeat cycle");
}

async fn exchange(client: &mut SocketLink, server: &mut SocketLink, payload: &'static [u8]) {
    let message = Bytes::from_static(payload);
    client
        .send
        .send(message.clone())
        .await
        .expect("send synthetic frame");
    assert_eq!(
        server
            .receive
            .next()
            .await
            .expect("server frame")
            .expect("valid server frame"),
        message
    );
    server
        .send
        .send(message.clone())
        .await
        .expect("send synthetic response");
    assert_eq!(
        client
            .receive
            .next()
            .await
            .expect("client frame")
            .expect("valid client frame"),
        message
    );
}

async fn scenario(root: &Path) {
    let first_issuer = test_issuer();
    let second_issuer = test_issuer();
    let a_dir = root.join("a");
    let b_dir = root.join("b");
    write_bundle(&a_dir, &first_issuer, "cpr-gateway.internal");
    write_bundle(&b_dir, &first_issuer, "cpr-gateway.internal");
    let a_address = free_address();
    let b_address = free_address();
    let directory = Arc::new(TestDirectory::default());
    directory
        .set_gateway_address("a", Some(a_address))
        .await
        .expect("register A");
    directory
        .set_gateway_address("b", Some(b_address))
        .await
        .expect("register B");
    let lifecycle = Arc::new(TestLifecycle(CancellationToken::new()));
    let a = SocketRelay::bind(
        relay_config(&a_dir, a_address),
        "a",
        lifecycle.clone(),
        directory.clone(),
    )
    .await
    .expect("bind A");
    let b = SocketRelay::bind(
        relay_config(&b_dir, b_address),
        "b",
        lifecycle.clone(),
        directory,
    )
    .await
    .expect("bind B");

    let (owner_tx, mut owner_rx) = tokio::sync::mpsc::unbounded_channel();
    b.clone().serve(Arc::new(HoldingOwner(owner_tx)));
    let (cancel_a, heartbeat_a, task_a) = start_heartbeat(a.clone());
    let (cancel_b, heartbeat_b, task_b) = start_heartbeat(b.clone());
    wait_for_cycle(&heartbeat_a, 1).await;
    wait_for_cycle(&heartbeat_b, 1).await;

    let mut old_client = a
        .open(
            "b",
            "attempt-1",
            "socket-1",
            "generation-1",
            Bytes::from_static(b"synthetic-scope"),
        )
        .await
        .expect("open synthetic relay");
    let mut old_server = owner_rx.recv().await.expect("synthetic owner link");
    exchange(
        &mut old_client,
        &mut old_server,
        b"synthetic-before-rotation",
    )
    .await;

    write_bundle(&a_dir, &second_issuer, "other-gateway.internal");
    write_bundle(&b_dir, &second_issuer, "other-gateway.internal");
    wait_for_cycle(&heartbeat_a, 2).await;
    wait_for_cycle(&heartbeat_b, 2).await;
    a.probe_peer("b")
        .await
        .expect("last valid certificates remain active");
    exchange(
        &mut old_client,
        &mut old_server,
        b"synthetic-after-rejection",
    )
    .await;

    write_bundle(&a_dir, &second_issuer, "cpr-gateway.internal");
    write_bundle(&b_dir, &second_issuer, "cpr-gateway.internal");
    wait_for_cycle(&heartbeat_a, 3).await;
    wait_for_cycle(&heartbeat_b, 3).await;
    a.probe_peer("b")
        .await
        .expect("new mutual TLS certificates active");
    exchange(
        &mut old_client,
        &mut old_server,
        b"synthetic-inflight-after-rotation",
    )
    .await;
    let mut new_client = a
        .open(
            "b",
            "attempt-2",
            "socket-2",
            "generation-2",
            Bytes::from_static(b"synthetic-scope"),
        )
        .await
        .expect("new connection uses rotated certificates");
    let mut new_server = owner_rx.recv().await.expect("new synthetic owner link");
    exchange(
        &mut new_client,
        &mut new_server,
        b"synthetic-after-rotation",
    )
    .await;

    let third_issuer = test_issuer();
    let not_before = time::OffsetDateTime::now_utc() + time::Duration::seconds(8);
    write_bundle_with_not_before(
        &a_dir,
        &third_issuer,
        "cpr-gateway.internal",
        Some(not_before),
    );
    write_bundle(&b_dir, &third_issuer, "cpr-gateway.internal");
    wait_for_cycle(&heartbeat_a, 4).await;
    wait_for_cycle(&heartbeat_b, 4).await;
    assert!(
        a.probe_peer("b").await.is_err(),
        "A must keep its prior certificate until the leaf is valid"
    );
    wait_for_cycle(&heartbeat_a, 5).await;
    wait_for_cycle(&heartbeat_b, 5).await;
    a.probe_peer("b")
        .await
        .expect("same not-yet-valid snapshot is retried after its validity begins");
    exchange(
        &mut old_client,
        &mut old_server,
        b"synthetic-inflight-after-delayed-rotation",
    )
    .await;

    cancel_a.cancel();
    cancel_b.cancel();
    task_a
        .await
        .expect("A heartbeat join")
        .expect("A heartbeat stop");
    task_b
        .await
        .expect("B heartbeat join")
        .expect("B heartbeat stop");
    lifecycle.0.cancel();
}

#[tokio::test]
async fn relay_tls_rotation_and_probe() {
    let root = tempfile::tempdir().expect("test root");
    scenario(root.path()).await;
}
