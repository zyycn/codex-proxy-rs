//! Gateway 内部中继 TLS 的轮换和无业务探活集成测试

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use gateway_core::{
    lifecycle::CancellationToken,
    task::{WorkerContribution, WorkerDaemonContext, WorkerRunnable},
    upstream::{
        ProxySocketBudget, ProxySocketLease, SocketDirectory, SocketLink, SocketOwner,
        SocketRegistration, SocketRelayPort,
    },
};
use gateway_host::{SocketRelay, config::GatewayRelayConfig, serve::ConnectionTracker};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
};

use super::{
    ADVERTISE, BIND, CHILD_PROCESS_ENV, MODE, Registration, TLS_DIR, assert_child_succeeded,
    child_command, unused_port,
};

const NAME: &str = "cpr-gateway.internal";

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

struct HoldingOwner(tokio::sync::mpsc::UnboundedSender<SocketLink>);
#[async_trait]
impl SocketOwner for HoldingOwner {
    async fn execute(&self, _: String, _: String, _: Bytes, link: SocketLink) {
        let _ = self.0.send(link);
    }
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

fn run_native(test: &str) -> std::process::Output {
    let root = tempfile::tempdir().unwrap();
    child_command(test)
        .env_remove(ADVERTISE)
        .env(MODE, "native")
        .env(BIND, format!("127.0.0.1:{}", unused_port()))
        .env(TLS_DIR, root.path())
        .output()
        .expect("run native relay child")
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

async fn open(relay: &SocketRelay, attempt: &str) -> std::io::Result<SocketLink> {
    relay
        .open(
            "b",
            attempt,
            "socket-1",
            "generation-1",
            Bytes::from_static(b"scope"),
        )
        .await
}

#[tokio::test]
async fn rotation_probes_one_peer_without_delegating_and_preserves_live_links() {
    const TEST: &str =
        "socket_relay::tls::rotation_probes_one_peer_without_delegating_and_preserves_live_links";
    if std::env::var(CHILD_PROCESS_ENV).as_deref() != Ok(TEST) {
        let output = run_native(TEST);
        let logs = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_child_succeeded(output);
        // A 能核对 B 的身份，B 发现旧地址已被另一实例复用
        assert_eq!(logs.matches("probe=").count(), 2, "{logs}");
        assert!(
            logs.contains("peer=b probe=\"success\" handshake=Some(Full)"),
            "{logs}"
        );
        assert!(
            logs.contains("peer=old-only probe=\"failure\" error_kind=InvalidData"),
            "{logs}"
        );
        assert!(logs.contains("stage=not_valid_yet"), "{logs}");
        assert!(logs.contains("stage=invalid_server_certificate"), "{logs}");
        return;
    }
    tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .init();
    let root = std::env::var_os(TLS_DIR).unwrap();
    tokio::time::timeout(Duration::from_secs(30), rotate(Path::new(&root)))
        .await
        .unwrap();
}

async fn rotate(root: &Path) {
    let directory = Arc::new(TestDirectory::default());
    let old = test_issuer();
    let new = test_issuer();
    write_bundle(root, &old, "wrong.internal");
    assert!(bind("bad-name", &directory).await.is_err());
    write_bundle(root, &old, NAME);
    let old_only = bind("old-only", &directory).await.unwrap();
    std::fs::write(
        root.join("tls.key"),
        KeyPair::generate().unwrap().serialize_pem(),
    )
    .unwrap();
    assert!(bind("bad-key", &directory).await.is_err());

    // 初始阶段信任两套根，允许各实例在不同时间切换叶证书
    write_bundle(root, &old, NAME);
    let roots = old.pem() + &new.pem();
    std::fs::write(root.join("ca.crt"), &roots).unwrap();
    let a = bind("a", &directory).await.unwrap();
    let b = bind("b", &directory).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let owner = Arc::new(HoldingOwner(tx));
    a.clone().serve(owner.clone());
    b.serve(owner);
    let mut client = open(&a, "before").await.unwrap();
    let mut server = rx.recv().await.unwrap();
    exchange(&mut client, &mut server, b"before").await;

    write_bundle(root, &new, "wrong.internal");
    std::fs::write(root.join("ca.crt"), &roots).unwrap();
    tokio::time::sleep(Duration::from_secs(6)).await;
    let mut fallback = open(&old_only, "fallback").await.unwrap();
    let mut fallback_server = rx.recv().await.unwrap();
    exchange(&mut fallback, &mut fallback_server, b"fallback").await;

    // 同一批文件先未生效，到期后必须自动重试
    let later = time::OffsetDateTime::now_utc() + time::Duration::seconds(6);
    write_bundle_with_not_before(root, &new, NAME, Some(later));
    std::fs::write(root.join("ca.crt"), &roots).unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let mut pending = open(&old_only, "pending").await.unwrap();
    let mut pending_server = rx.recv().await.unwrap();
    exchange(&mut pending, &mut pending_server, b"pending").await;
    directory
        .set_gateway_address("old-only", directory.gateway_address("a").await)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(open(&old_only, "stale-trust").await.is_err());
    assert_eq!(directory.authorizations.load(Ordering::Relaxed), 3);
    assert_eq!(directory.redemptions.load(Ordering::Relaxed), 3);
    assert!(rx.try_recv().is_err());
    exchange(&mut client, &mut server, b"still-open").await;
    let mut fresh = open(&a, "after").await.unwrap();
    let mut fresh_server = rx.recv().await.unwrap();
    exchange(&mut fresh, &mut fresh_server, b"rotated").await;
}

#[tokio::test]
async fn expired_intermediate_withdraws_address_until_replacement() {
    const TEST: &str =
        "socket_relay::tls::expired_intermediate_withdraws_address_until_replacement";
    if std::env::var(CHILD_PROCESS_ENV).as_deref() != Ok(TEST) {
        assert_child_succeeded(run_native(TEST));
        return;
    }
    let root = std::env::var_os(TLS_DIR).unwrap();
    let root = Path::new(&root);
    let issuer = test_issuer();
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "short lived intermediate");
    params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    params.not_after = time::OffsetDateTime::now_utc() + time::Duration::seconds(2);
    let intermediate =
        CertifiedIssuer::signed_by(params, KeyPair::generate().unwrap(), &issuer).unwrap();
    write_bundle(root, &intermediate, NAME);
    let leaf = std::fs::read_to_string(root.join("tls.crt")).unwrap();
    std::fs::write(root.join("ca.crt"), issuer.pem()).unwrap();
    std::fs::write(root.join("tls.crt"), leaf + &intermediate.pem()).unwrap();
    let directory = Arc::new(TestDirectory::default());
    let relay = bind("b", &directory).await.unwrap();
    relay.clone().serve(Arc::new(super::CountingOwner::new()));
    let (cancel, heartbeat, task) = start_heartbeat(relay);
    wait_for_cycle(&heartbeat, 1).await;
    assert!(directory.gateway_address("b").await.is_some());
    wait_for_cycle(&heartbeat, 2).await;
    assert!(directory.gateway_address("b").await.is_none());
    write_bundle(root, &issuer, NAME);
    wait_for_cycle(&heartbeat, 3).await;
    if directory.gateway_address("b").await.is_none() {
        wait_for_cycle(&heartbeat, 4).await;
    }
    assert!(directory.gateway_address("b").await.is_some());
    cancel.cancel();
    task.await.unwrap().unwrap();
}
