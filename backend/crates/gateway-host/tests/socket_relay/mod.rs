//! 验证 Gateway 中继的网格配置、失败关闭与一次性委托

mod probe;
mod tls;

use std::{
    collections::{HashMap, HashSet},
    io,
    net::{SocketAddr, TcpListener as StdTcpListener},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use gateway_core::{
    lifecycle::CancellationToken,
    upstream::{
        ProxySocketBudget, ProxySocketLease, SocketDirectory, SocketLink, SocketOwner,
        SocketRegistration,
    },
};
use gateway_host::{SocketRelay, config::GatewayRelayConfig, serve::ConnectionTracker};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, net::TcpStream, sync::Notify};

use crate::support::host::{CHILD_PROCESS_ENV, child_command};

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

#[derive(Default)]
struct TestDirectory {
    addresses: RwLock<HashMap<String, SocketAddr>>,
    authorizations: AtomicUsize,
    redemptions: AtomicUsize,
}

#[async_trait]
impl ProxySocketBudget for TestDirectory {
    async fn acquire_proxy(
        &self,
        _: &str,
        _: usize,
    ) -> std::io::Result<Option<Box<dyn ProxySocketLease>>> {
        Ok(None)
    }
}

#[async_trait]
impl SocketDirectory for TestDirectory {
    async fn set_gateway_address(
        &self,
        instance: &str,
        address: Option<SocketAddr>,
    ) -> std::io::Result<()> {
        let mut addresses = self.addresses.write().expect("directory lock");
        if let Some(address) = address {
            addresses.insert(instance.to_owned(), address);
        } else {
            addresses.remove(instance);
        }
        Ok(())
    }

    async fn gateway_address(&self, instance: &str) -> Option<SocketAddr> {
        self.addresses
            .read()
            .expect("directory lock")
            .get(instance)
            .copied()
    }

    async fn publish(&self, _: &str, _: &str) -> std::io::Result<Box<dyn SocketRegistration>> {
        Ok(Box::new(Registration))
    }

    async fn authorize(&self, _: &str, _: &str) -> std::io::Result<()> {
        self.authorizations.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> std::io::Result<()> {
        self.redemptions.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

async fn bind(instance: &str, directory: &Arc<TestDirectory>) -> std::io::Result<Arc<SocketRelay>> {
    let mut config = GatewayRelayConfig::from_env("cluster-1".to_owned())
        .await
        .unwrap();
    config.bind.set_port(unused_port());
    config.advertise = config.bind;
    let address = config.bind;
    let relay = SocketRelay::bind(
        config,
        instance,
        Arc::new(ConnectionTracker::new(CancellationToken::new())),
        directory.clone(),
    )
    .await?;
    directory
        .set_gateway_address(instance, Some(address))
        .await?;
    Ok(relay)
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
    if std::env::var(CHILD_PROCESS_ENV).as_deref() == Ok(TEST) {
        let config = GatewayRelayConfig::from_env("cluster-1".to_owned())
            .await
            .expect("relay configuration");
        let directory = Arc::new(ReplayDirectory::new(String::new()));
        let relay = SocketRelay::bind(
            config,
            "gateway-a",
            Arc::new(ConnectionTracker::new(CancellationToken::new())),
            directory,
        )
        .await;
        if std::env::var(MODE).as_deref() == Ok("mesh") {
            relay.expect("mesh bind without TLS files");
        } else {
            assert!(
                relay.is_err(),
                "native mode accepted missing or invalid TLS files"
            );
        }
        return;
    }

    let mesh_port = unused_port();
    let mesh_output = child_command(TEST)
        .env_remove(ADVERTISE)
        .env(MODE, "mesh")
        .env(BIND, format!("127.0.0.1:{mesh_port}"))
        .env_remove(TLS_DIR)
        .output()
        .expect("run mesh child");
    assert_child_succeeded(mesh_output);

    let dir = tempfile::tempdir().unwrap();
    let mut native = child_command(TEST);
    native
        .env_remove(ADVERTISE)
        .env_remove(MODE)
        .env(BIND, format!("127.0.0.1:{mesh_port}"))
        .env(TLS_DIR, dir.path());
    assert_child_succeeded(
        native
            .output()
            .expect("run default mode without certificates"),
    );

    std::fs::write(
        dir.path().join("ca.crt"),
        "-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    native.env(MODE, "native");
    assert_child_succeeded(native.output().expect("run native mode with invalid CA"));
}

#[tokio::test]
async fn mesh_relay_rejects_a_second_redemption_of_the_same_delegation() {
    const TEST: &str =
        "socket_relay::mesh_relay_rejects_a_second_redemption_of_the_same_delegation";
    if std::env::var(CHILD_PROCESS_ENV).as_deref() != Ok(TEST) {
        let port = unused_port();
        let output = child_command(TEST)
            .env_remove(ADVERTISE)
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
    let lifecycle = Arc::new(ConnectionTracker::new(CancellationToken::new()));
    let relay = SocketRelay::bind(config, "gateway-a", lifecycle, directory.clone())
        .await
        .expect("bind mesh relay without native TLS");
    let owner = Arc::new(CountingOwner::new());
    relay.serve(owner.clone());

    let first_execution = owner.first_execution.notified();
    send_authorization(address, &header).await;
    tokio::time::timeout(Duration::from_secs(2), first_execution)
        .await
        .expect("first delegation reached its owner");

    // 子进程使用独立的单线程运行时，重复委托被拒后不应留下新的保活任务
    let runtime = tokio::runtime::Handle::current().metrics();
    let before_replay = runtime.num_alive_tasks();
    let duplicate_rejection = directory.duplicate_rejected.notified();
    send_authorization(address, &header).await;
    tokio::time::timeout(Duration::from_secs(2), duplicate_rejection)
        .await
        .expect("second redemption was rejected");

    assert_eq!(directory.redemption_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(directory.successful_redemptions.load(Ordering::SeqCst), 1);
    assert_eq!(owner.executions.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.num_alive_tasks(), before_replay);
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
