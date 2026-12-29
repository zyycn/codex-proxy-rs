//! 验证 Gateway 中继的网格配置、失败关闭与一次性委托

use std::{
    collections::HashSet,
    io,
    net::{SocketAddr, TcpListener as StdTcpListener},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use gateway_core::{
    lifecycle::{CancellationToken, ConnectionDraining, ConnectionGuard, ConnectionLifecycle},
    upstream::{
        ProxySocketBudget, ProxySocketLease, SocketDirectory, SocketLink, SocketOwner,
        SocketRegistration,
    },
};
use gateway_host::{SocketRelay, config::GatewayRelayConfig};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, net::TcpStream, sync::Notify};

const CHILD_ENV: &str = "CPR_SOCKET_RELAY_TEST_CHILD";
const CASE_ENV: &str = "CPR_SOCKET_RELAY_TEST_CASE";
const BIND: &str = "CPR_CLUSTER_BIND";
const ADVERTISE: &str = "CPR_CLUSTER_ADVERTISE";
const MODE: &str = "CPR_GATEWAY_RELAY_MODE";
const TLS_DIR: &str = "CPR_GATEWAY_TLS_DIR";

#[derive(Serialize)]
struct Authorization {
    version: u8,
    cluster: String,
    source: String,
    target: String,
    attempt: String,
    socket: String,
    generation: String,
    scope: String,
}

struct Registration;

impl SocketRegistration for Registration {
    fn superseded(self: Box<Self>) {}
}

struct ReplayDirectory {
    expected_scope: String,
    redeemed: Mutex<HashSet<String>>,
    redemption_attempts: AtomicUsize,
    successful_redemptions: AtomicUsize,
    duplicate_rejected: Notify,
}

impl ReplayDirectory {
    fn new(expected_scope: String) -> Self {
        Self {
            expected_scope,
            redeemed: Mutex::new(HashSet::new()),
            redemption_attempts: AtomicUsize::new(0),
            successful_redemptions: AtomicUsize::new(0),
            duplicate_rejected: Notify::new(),
        }
    }
}

#[async_trait]
impl ProxySocketBudget for ReplayDirectory {
    async fn acquire_proxy(
        &self,
        _: &str,
        _: usize,
    ) -> io::Result<Option<Box<dyn ProxySocketLease>>> {
        Ok(None)
    }
}

#[async_trait]
impl SocketDirectory for ReplayDirectory {
    async fn set_gateway_address(&self, _: &str, _: Option<SocketAddr>) -> io::Result<()> {
        Ok(())
    }

    async fn gateway_address(&self, instance: &str) -> Option<SocketAddr> {
        (instance == "gateway-b").then(|| "127.0.0.1:8443".parse().expect("test address"))
    }

    async fn publish(&self, _: &str, _: &str) -> io::Result<Box<dyn SocketRegistration>> {
        Ok(Box::new(Registration))
    }

    async fn authorize(&self, _: &str, _: &str) -> io::Result<()> {
        Ok(())
    }

    async fn redeem(
        &self,
        attempt: &str,
        scope: &str,
        socket: &str,
        generation: &str,
    ) -> io::Result<()> {
        self.redemption_attempts.fetch_add(1, Ordering::SeqCst);
        if attempt != "attempt-1"
            || scope != self.expected_scope
            || socket != "socket-1"
            || generation != "generation-1"
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let first_redemption = self
            .redeemed
            .lock()
            .expect("redemption mutex")
            .insert(attempt.to_owned());
        if !first_redemption {
            self.duplicate_rejected.notify_one();
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.successful_redemptions.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct CountingOwner {
    executions: AtomicUsize,
    first_execution: Notify,
}

struct TestLifecycle {
    cancellation: CancellationToken,
}

struct TestConnectionGuard;

impl ConnectionGuard for TestConnectionGuard {}

impl ConnectionLifecycle for TestLifecycle {
    fn try_register(&self) -> Result<Box<dyn ConnectionGuard>, ConnectionDraining> {
        Ok(Box::new(TestConnectionGuard))
    }

    fn cancellation(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    fn is_draining(&self) -> bool {
        false
    }
}

impl CountingOwner {
    fn new() -> Self {
        Self {
            executions: AtomicUsize::new(0),
            first_execution: Notify::new(),
        }
    }
}

#[async_trait]
impl SocketOwner for CountingOwner {
    async fn execute(&self, _: String, _: String, _: Bytes, _: SocketLink) {
        self.executions.fetch_add(1, Ordering::SeqCst);
        self.first_execution.notify_one();
    }
}

#[tokio::test]
async fn mesh_mode_binds_without_certificate_files_and_native_mode_fails_closed() {
    const TEST: &str =
        "socket_relay::mesh_mode_binds_without_certificate_files_and_native_mode_fails_closed";
    if std::env::var(CHILD_ENV).as_deref() == Ok(TEST) {
        let bind = std::env::var(BIND).expect("bind address");
        let case = std::env::var(CASE_ENV).expect("test case");
        let config = GatewayRelayConfig::from_env("cluster-1".to_owned())
            .await
            .expect("relay configuration");
        let directory = Arc::new(ReplayDirectory::new(String::new()));
        let relay = SocketRelay::bind(
            config,
            "gateway-a",
            Arc::new(TestLifecycle {
                cancellation: CancellationToken::new(),
            }),
            directory,
        )
        .await;
        match case.as_str() {
            "mesh" => assert!(relay.is_ok(), "mesh bind failed for {bind}"),
            "native" => assert!(relay.is_err(), "native mode accepted missing TLS files"),
            _ => panic!("unknown test case {case}"),
        }
        return;
    }

    let mesh_port = unused_port();
    let mesh_output = child_command(TEST, "mesh")
        .env(MODE, "mesh")
        .env(BIND, format!("127.0.0.1:{mesh_port}"))
        .env_remove(TLS_DIR)
        .output()
        .expect("run mesh child");
    assert_child_succeeded(mesh_output);

    let native_port = unused_port();
    let missing_tls =
        std::env::temp_dir().join(format!("cpr-relay-missing-tls-{}", uuid::Uuid::new_v4()));
    let native_output = child_command(TEST, "native")
        .env_remove(MODE)
        .env(BIND, format!("127.0.0.1:{native_port}"))
        .env(TLS_DIR, missing_tls)
        .output()
        .expect("run native child");
    assert_child_succeeded(native_output);
}

#[tokio::test]
async fn mesh_relay_rejects_a_second_redemption_of_the_same_delegation() {
    const TEST: &str =
        "socket_relay::mesh_relay_rejects_a_second_redemption_of_the_same_delegation";
    if std::env::var(CHILD_ENV).as_deref() != Ok(TEST) {
        let port = unused_port();
        let output = child_command(TEST, "replay")
            .env(MODE, "mesh")
            .env(BIND, format!("127.0.0.1:{port}"))
            .env_remove(TLS_DIR)
            .output()
            .expect("run replay child");
        assert_child_succeeded(output);
        return;
    }

    let config = GatewayRelayConfig::from_env("cluster-1".to_owned())
        .await
        .expect("mesh relay configuration");
    let address = config.bind;
    let authorization = Authorization {
        version: 1,
        cluster: "cluster-1".to_owned(),
        source: "gateway-b".to_owned(),
        target: "gateway-a".to_owned(),
        attempt: "attempt-1".to_owned(),
        socket: "socket-1".to_owned(),
        generation: "generation-1".to_owned(),
        scope: "responses".to_owned(),
    };
    let header = serde_json::to_vec(&authorization).expect("authorization frame");
    let scope = hex::encode(Sha256::digest(&header));
    let directory = Arc::new(ReplayDirectory::new(scope));
    let lifecycle = Arc::new(TestLifecycle {
        cancellation: CancellationToken::new(),
    });
    let relay = SocketRelay::bind(config, "gateway-a", lifecycle.clone(), directory.clone())
        .await
        .expect("bind mesh relay without native TLS");
    let owner = Arc::new(CountingOwner::new());
    relay.serve(owner.clone());

    let first_execution = owner.first_execution.notified();
    send_authorization(address, &header).await;
    tokio::time::timeout(Duration::from_secs(2), first_execution)
        .await
        .expect("first delegation reached its owner");

    let duplicate_rejection = directory.duplicate_rejected.notified();
    send_authorization(address, &header).await;
    tokio::time::timeout(Duration::from_secs(2), duplicate_rejection)
        .await
        .expect("second redemption was rejected");

    assert_eq!(directory.redemption_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(directory.successful_redemptions.load(Ordering::SeqCst), 1);
    assert_eq!(owner.executions.load(Ordering::SeqCst), 1);
    lifecycle.cancellation.cancel();
}

fn child_command(test: &str, case: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("test executable"));
    command
        .args(["--exact", test, "--nocapture"])
        .env(CHILD_ENV, test)
        .env(CASE_ENV, case)
        .env("RUST_LOG", "off")
        .env_remove(ADVERTISE);
    command
}

fn unused_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .expect("reserve ephemeral port")
        .local_addr()
        .expect("read ephemeral port")
        .port()
}

fn assert_child_succeeded(output: std::process::Output) {
    assert!(
        output.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn send_authorization(address: SocketAddr, header: &[u8]) {
    let mut client = TcpStream::connect(address).await.expect("connect relay");
    let length = u32::try_from(header.len()).expect("frame length");
    client
        .write_all(&length.to_be_bytes())
        .await
        .expect("write frame length");
    client.write_all(header).await.expect("write authorization");
}
