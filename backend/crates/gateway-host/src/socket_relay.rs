//! Gateway 之间的单次委托，独立监听、双向 TLS 和一次性授权

use std::{
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{
    StreamExt,
    future::{BoxFuture, join_all},
};
use gateway_core::{
    health::{HealthProbe, HealthState},
    lifecycle::ConnectionLifecycle,
    task::{
        DaemonRestartPolicy, DaemonTask, WorkerContribution, WorkerDaemonContext,
        WorkerDefinitionError, WorkerId, WorkerKind, WorkerRegistration, WorkerRunnable,
        WorkerTaskError,
    },
    upstream::{SocketDirectory, SocketLink, SocketOwner, SocketRelayPort},
};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::WebPkiClientVerifier,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, Semaphore},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::config::GatewayRelayConfig;

const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const KEEP_ALIVE: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HELLO: usize = 256 * 1024;
const GATEWAY_NAME: &str = "cpr-gateway.internal";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(2);
const TLS_HEALTH_REQUEST: &[u8] = b"CPR-RELAY-TLS-HEALTH-v1";
const TLS_HEALTH_RESPONSE: &[u8] = b"CPR-RELAY-TLS-HEALTH-OK-v1";

pub struct SocketRelay {
    cluster: String,
    instance: String,
    advertise: SocketAddr,
    directory: Arc<dyn SocketDirectory>,
    listener: TcpListener,
    tls_dir: PathBuf,
    tls: RwLock<TlsState>,
    lifecycle: Arc<dyn ConnectionLifecycle>,
}

struct TlsState {
    active: Arc<RelayTls>,
    rejected_digest: Option<[u8; 32]>,
}

struct RelayTls {
    acceptor: TlsAcceptor,
    connector: TlsConnector,
    bundle_digest: [u8; 32],
    identity: RelayCertificateIdentity,
}

#[derive(Clone, Debug)]
struct RelayCertificateIdentity {
    sha256: String,
    not_before: i64,
    not_after: i64,
}

struct RelayTlsFiles {
    ca: Vec<u8>,
    certificate: Vec<u8>,
    key: Vec<u8>,
    digest: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

impl SocketRelay {
    /// 证书链必须由本部署 Gateway 专属根签发，禁用系统信任与环境代理
    pub async fn bind(
        config: GatewayRelayConfig,
        instance: &str,
        lifecycle: Arc<dyn ConnectionLifecycle>,
        directory: Arc<dyn SocketDirectory>,
    ) -> io::Result<Arc<Self>> {
        let tls_dir = config.tls_dir;
        let files = read_tls_files(&tls_dir)?;
        let active = Arc::new(
            build_tls(&files)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.stage))?,
        );
        tracing::info!(
            instance = %instance,
            certificate_sha256 = %active.identity.sha256,
            certificate_not_before = active.identity.not_before,
            certificate_not_after = active.identity.not_after,
            "gateway relay certificate set loaded"
        );
        Ok(Arc::new(Self {
            cluster: config.cluster,
            instance: instance.to_owned(),
            advertise: config.advertise,
            directory,
            listener: TcpListener::bind(config.bind).await?,
            tls_dir,
            tls: RwLock::new(TlsState {
                active,
                rejected_digest: None,
            }),
            lifecycle,
        }))
    }

    pub fn heartbeat(
        self: Arc<Self>,
        probes: Vec<Arc<dyn HealthProbe>>,
    ) -> Result<WorkerContribution, WorkerDefinitionError> {
        let task = GatewayHeartbeat {
            relay: self,
            probes: probes
                .into_iter()
                .filter(|p| p.required_for_readiness())
                .collect(),
        };
        Ok(WorkerContribution::Registration(
            WorkerRegistration::try_new(
                WorkerId::try_new(WorkerKind::RuntimeSnapshotReconciliation, "gateway-address")?,
                WorkerRunnable::Daemon {
                    restart: DaemonRestartPolicy::try_new(
                        Duration::from_secs(1),
                        HEARTBEAT_INTERVAL,
                    )?,
                    task: Box::new(task),
                },
            )?,
        ))
    }

    pub fn serve(self: Arc<Self>, owner: Arc<dyn SocketOwner>) {
        tokio::spawn(async move {
            let drain = self.lifecycle.draining();
            // 仅约束未完成认证的并行握手，已获准的在途委托受原请求预算管理
            let handshakes = Arc::new(Semaphore::new(128));
            loop {
                let accepted = tokio::select! {
                    biased;
                    () = drain.cancelled() => break,
                    accepted = self.listener.accept() => accepted,
                };
                let Ok((socket, _)) = accepted else {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                };
                let Ok(permit) = handshakes.clone().try_acquire_owned() else {
                    continue;
                };
                let host = self.clone();
                let owner = owner.clone();
                tokio::spawn(async move {
                    let Ok(Ok(Some((auth, link)))) =
                        tokio::time::timeout(OPEN_TIMEOUT, host.accept(socket)).await
                    else {
                        return;
                    };
                    drop(permit);
                    let Ok(_active) = host.lifecycle.try_register() else {
                        return;
                    };
                    let stop = host.lifecycle.cancellation();
                    tokio::select! {
                        () = stop.cancelled() => {}
                        () = owner.execute(auth.socket, auth.generation, auth.scope.into(), link) => {}
                    }
                });
            }
        });
    }

    async fn accept(&self, socket: TcpStream) -> io::Result<Option<(Authorization, SocketLink)>> {
        socket.set_nodelay(true)?;
        let tls = self.active_tls()?;
        let mut stream = tls.acceptor.accept(socket).await?;
        let peer_identity = peer_certificate_identity(stream.get_ref().1.peer_certificates())?;
        tracing::info!(
            instance = %self.instance,
            certificate_sha256 = %tls.identity.sha256,
            certificate_not_before = tls.identity.not_before,
            certificate_not_after = tls.identity.not_after,
            peer_certificate_sha256 = %peer_identity.sha256,
            peer_certificate_not_before = peer_identity.not_before,
            peer_certificate_not_after = peer_identity.not_after,
            "gateway relay mutual TLS handshake accepted"
        );
        let header = read_frame(&mut stream, MAX_HELLO).await?;
        if header.as_ref() == TLS_HEALTH_REQUEST {
            write_frame(&mut stream, TLS_HEALTH_RESPONSE).await?;
            return Ok(None);
        }
        let auth: Authorization = serde_json::from_slice(&header)?;
        if auth.version != 1
            || auth.cluster != self.cluster
            || auth.target != self.instance
            || auth.source == self.instance
            || self.directory.gateway_address(&auth.source).await.is_none()
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.directory
            .redeem(
                &auth.attempt,
                &hex::encode(Sha256::digest(&header)),
                &auth.socket,
                &auth.generation,
            )
            .await?;
        Ok(Some((auth, link(stream))))
    }

    fn active_tls(&self) -> io::Result<Arc<RelayTls>> {
        let tls = self
            .tls
            .read()
            .map_err(|_| io::Error::other("relay TLS state unavailable"))?
            .active
            .clone();
        tls.ensure_valid_now()?;
        Ok(tls)
    }

    fn reload_tls(&self) -> io::Result<bool> {
        let files = read_tls_files(&self.tls_dir)?;
        let mut state = self
            .tls
            .write()
            .map_err(|_| io::Error::other("relay TLS state unavailable"))?;
        let candidate = match reload_tls_state(&mut state, &files) {
            Ok(Some(candidate)) => candidate,
            Ok(None) => return Ok(false),
            Err(error) => {
                tracing::error!(
                    instance = %self.instance,
                    stage = error.stage,
                    "relay TLS replacement rejected; retaining the last valid certificate set"
                );
                return Err(io::Error::other(error.stage));
            }
        };
        tracing::info!(
            instance = %self.instance,
            certificate_sha256 = %candidate.identity.sha256,
            certificate_not_before = candidate.identity.not_before,
            certificate_not_after = candidate.identity.not_after,
            "relay TLS certificate set activated"
        );
        Ok(true)
    }

    /// 执行无业务数据的 Gateway 对端双向 TLS 健康握手
    pub async fn probe_peer(&self, target: &str) -> io::Result<()> {
        if target == self.instance {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        tokio::time::timeout(OPEN_TIMEOUT, async {
            let (local_identity, peer_identity) = self.probe_peer_once(target).await?;
            tracing::info!(
                instance = %self.instance,
                peer = %target,
                certificate_sha256 = %local_identity.sha256,
                certificate_not_before = local_identity.not_before,
                certificate_not_after = local_identity.not_after,
                peer_certificate_sha256 = %peer_identity.sha256,
                peer_certificate_not_before = peer_identity.not_before,
                peer_certificate_not_after = peer_identity.not_after,
                "gateway relay mutual TLS health check succeeded"
            );
            Ok(())
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
    }

    async fn probe_peer_once(
        &self,
        target: &str,
    ) -> io::Result<(RelayCertificateIdentity, RelayCertificateIdentity)> {
        let address = self
            .directory
            .gateway_address(target)
            .await
            .ok_or(io::ErrorKind::NotConnected)?;
        let tls = self.active_tls()?;
        let tcp = TcpStream::connect(address).await?;
        tcp.set_nodelay(true)?;
        let name = GATEWAY_NAME.try_into().map_err(io::Error::other)?;
        let mut stream = tls.connector.connect(name, tcp).await?;
        let peer_identity = peer_certificate_identity(stream.get_ref().1.peer_certificates())?;
        write_frame(&mut stream, TLS_HEALTH_REQUEST).await?;
        let response = read_frame(&mut stream, 64).await?;
        if response.as_ref() != TLS_HEALTH_RESPONSE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((tls.identity.clone(), peer_identity))
    }
}

#[derive(Debug)]
struct TlsBuildError {
    stage: &'static str,
}

fn read_tls_files(directory: &std::path::Path) -> io::Result<RelayTlsFiles> {
    let read_once = || -> io::Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        Ok((
            std::fs::read(directory.join("ca.crt"))?,
            std::fs::read(directory.join("tls.crt"))?,
            std::fs::read(directory.join("tls.key"))?,
        ))
    };
    let first = read_once()?;
    let second = read_once()?;
    if first != second {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "relay TLS files changed during snapshot",
        ));
    }
    let mut digest = Sha256::new();
    for bytes in [&first.0, &first.1, &first.2] {
        digest.update((bytes.len() as u64).to_be_bytes());
        digest.update(bytes);
    }
    Ok(RelayTlsFiles {
        ca: first.0,
        certificate: first.1,
        key: first.2,
        digest: digest.finalize().into(),
    })
}

fn reload_tls_state(
    state: &mut TlsState,
    files: &RelayTlsFiles,
) -> Result<Option<Arc<RelayTls>>, TlsBuildError> {
    if state.active.bundle_digest == files.digest || state.rejected_digest == Some(files.digest) {
        return Ok(None);
    }
    let candidate = match build_tls(files) {
        Ok(candidate) => Arc::new(candidate),
        Err(error) => {
            state.rejected_digest = Some(files.digest);
            return Err(error);
        }
    };
    state.active = candidate.clone();
    state.rejected_digest = None;
    Ok(Some(candidate))
}

fn build_tls(files: &RelayTlsFiles) -> Result<RelayTls, TlsBuildError> {
    let certificates = |bytes: &[u8], stage| -> Result<Vec<_>, TlsBuildError> {
        CertificateDer::pem_slice_iter(bytes)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| TlsBuildError { stage })
    };
    let roots = certificates(&files.ca, "invalid_ca_bundle")?;
    let cert = certificates(&files.certificate, "invalid_leaf_chain")?;
    let leaf = cert.first().ok_or(TlsBuildError {
        stage: "missing_leaf_certificate",
    })?;
    let (_, parsed) =
        x509_parser::parse_x509_certificate(leaf.as_ref()).map_err(|_| TlsBuildError {
            stage: "invalid_leaf_certificate",
        })?;
    let identity = RelayCertificateIdentity {
        sha256: hex::encode(Sha256::digest(leaf.as_ref())),
        not_before: parsed.validity().not_before.timestamp(),
        not_after: parsed.validity().not_after.timestamp(),
    };
    let now = chrono::Utc::now().timestamp();
    if now < identity.not_before || now >= identity.not_after {
        return Err(TlsBuildError {
            stage: "leaf_certificate_outside_validity",
        });
    }
    let key = PrivateKeyDer::from_pem_slice(&files.key).map_err(|_| TlsBuildError {
        stage: "invalid_private_key",
    })?;
    let mut root_store = RootCertStore::empty();
    for certificate in roots {
        root_store.add(certificate).map_err(|_| TlsBuildError {
            stage: "invalid_ca_certificate",
        })?;
    }
    let roots = Arc::new(root_store);
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
        .build()
        .map_err(|_| TlsBuildError {
            stage: "invalid_client_verifier",
        })?;
    let server = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| TlsBuildError {
            stage: "invalid_tls_versions",
        })?
        .with_client_cert_verifier(verifier)
        .with_single_cert(cert.clone(), key.clone_key())
        .map_err(|_| TlsBuildError {
            stage: "certificate_key_mismatch_or_invalid_server_chain",
        })?;
    let client = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| TlsBuildError {
            stage: "invalid_tls_versions",
        })?
        .with_root_certificates(roots)
        .with_client_auth_cert(cert, key)
        .map_err(|_| TlsBuildError {
            stage: "certificate_key_mismatch_or_invalid_client_chain",
        })?;
    Ok(RelayTls {
        acceptor: TlsAcceptor::from(Arc::new(server)),
        connector: TlsConnector::from(Arc::new(client)),
        bundle_digest: files.digest,
        identity,
    })
}

fn peer_certificate_identity(
    certificates: Option<&[CertificateDer<'_>]>,
) -> io::Result<RelayCertificateIdentity> {
    let certificate = certificates
        .and_then(|certificates| certificates.first())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "peer certificate missing"))?;
    let (_, parsed) = x509_parser::parse_x509_certificate(certificate.as_ref())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "peer certificate invalid"))?;
    Ok(RelayCertificateIdentity {
        sha256: hex::encode(Sha256::digest(certificate.as_ref())),
        not_before: parsed.validity().not_before.timestamp(),
        not_after: parsed.validity().not_after.timestamp(),
    })
}

impl RelayTls {
    fn ensure_valid_now(&self) -> io::Result<()> {
        let now = chrono::Utc::now().timestamp();
        if now < self.identity.not_before || now >= self.identity.not_after {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "active relay certificate is outside its validity period",
            ));
        }
        Ok(())
    }
}

struct GatewayHeartbeat {
    relay: Arc<SocketRelay>,
    probes: Vec<Arc<dyn HealthProbe>>,
}

impl DaemonTask for GatewayHeartbeat {
    fn run(&self, context: WorkerDaemonContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let relay = &self.relay;
            loop {
                tokio::select! {
                    biased;
                    () = context.cancellation().cancelled() => break,
                    _ = tick.tick() => {},
                }
                if let Err(error) = relay.reload_tls() {
                    tracing::error!(
                        instance = %relay.instance,
                        error_kind = ?error.kind(),
                        "relay TLS reload failed; the active certificate set was retained"
                    );
                }
                let checks = join_all(self.probes.iter().map(|probe| probe.check()));
                let ready = tokio::time::timeout(HEARTBEAT_TIMEOUT, checks)
                    .await
                    .is_ok_and(|states| {
                        states
                            .iter()
                            .all(|state| matches!(state, HealthState::Healthy))
                    })
                    && relay.active_tls().is_ok();
                let address = (ready && !relay.lifecycle.is_draining()).then_some(relay.advertise);
                tokio::time::timeout(
                    HEARTBEAT_TIMEOUT,
                    relay
                        .directory
                        .set_gateway_address(&relay.instance, address),
                )
                .await
                .map_err(|_| WorkerTaskError::safe("网关地址登记超时"))?
                .map_err(|error| WorkerTaskError::safe("网关地址登记失败").with_source(error))?;
                context.succeeded();
            }
            // 异常退出或撤销失败时由 Redis 到期清理
            let _ = tokio::time::timeout(
                HEARTBEAT_TIMEOUT,
                relay.directory.set_gateway_address(&relay.instance, None),
            )
            .await;
            Ok(())
        })
    }
}

#[async_trait]
impl SocketRelayPort for SocketRelay {
    fn instance_id(&self) -> &str {
        &self.instance
    }
    fn directory(&self) -> &dyn SocketDirectory {
        self.directory.as_ref()
    }

    async fn open(
        &self,
        target: &str,
        attempt: &str,
        socket: &str,
        generation: &str,
        scope: Bytes,
    ) -> io::Result<SocketLink> {
        if self.lifecycle.is_draining() || target == self.instance {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        tokio::time::timeout(OPEN_TIMEOUT, async {
            let address = self
                .directory
                .gateway_address(target)
                .await
                .ok_or(io::ErrorKind::NotConnected)?;
            let header = serde_json::to_vec(&Authorization {
                version: 1,
                cluster: self.cluster.clone(),
                source: self.instance.clone(),
                target: target.to_owned(),
                attempt: attempt.to_owned(),
                socket: socket.to_owned(),
                generation: generation.to_owned(),
                scope: String::from_utf8(scope.to_vec()).map_err(|_| io::ErrorKind::InvalidData)?,
            })?;
            if header.len() > MAX_HELLO {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let tls = self.active_tls()?;
            let tcp = TcpStream::connect(address).await?;
            tcp.set_nodelay(true)?;
            let name = GATEWAY_NAME.try_into().map_err(io::Error::other)?;
            let mut stream = tls.connector.connect(name, tcp).await?;
            let peer_identity = peer_certificate_identity(stream.get_ref().1.peer_certificates())?;
            tracing::info!(
                instance = %self.instance,
                peer = %target,
                certificate_sha256 = %tls.identity.sha256,
                certificate_not_before = tls.identity.not_before,
                certificate_not_after = tls.identity.not_after,
                peer_certificate_sha256 = %peer_identity.sha256,
                peer_certificate_not_before = peer_identity.not_before,
                peer_certificate_not_after = peer_identity.not_after,
                "gateway relay mutual TLS handshake completed"
            );
            self.directory
                .authorize(attempt, &hex::encode(Sha256::digest(&header)))
                .await?;
            write_frame(&mut stream, &header).await?;
            Ok(link(stream))
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
    }
}

// 长度只用于限流读取，不能根据对端的长度预分配内存
async fn read_frame(reader: &mut (impl AsyncRead + Unpin), limit: usize) -> io::Result<Bytes> {
    let len = reader.read_u32().await? as usize;
    if len > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut frame = Vec::new();
    if reader.take(len as u64).read_to_end(&mut frame).await? != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Bytes::from(frame))
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> io::Result<()> {
    let len = u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    writer.write_u32(len).await?;
    writer.write_all(bytes).await?;
    writer.flush().await
}

fn link(stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static) -> SocketLink {
    let (reader, writer) = tokio::io::split(stream);
    let writer = Arc::new(Mutex::new(writer));
    let weak = Arc::downgrade(&writer);
    // 空帧只用于探活，不能刷新 Provider 的业务超时
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(KEEP_ALIVE).await;
            let Some(writer) = weak.upgrade() else { break };
            let Ok(mut guard) = writer.try_lock() else {
                continue;
            };
            if !matches!(
                tokio::time::timeout(KEEP_ALIVE, write_frame(&mut *guard, &[])).await,
                Ok(Ok(()))
            ) {
                let _ = tokio::time::timeout(KEEP_ALIVE, guard.shutdown()).await;
                break;
            }
        }
    });
    let send = futures::sink::unfold(writer, |writer, bytes: Bytes| async move {
        tokio::time::timeout(IO_TIMEOUT, write_frame(&mut *writer.lock().await, &bytes))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
        Ok::<_, io::Error>(writer)
    });
    let receive = futures::stream::try_unfold(reader, |mut reader| async move {
        loop {
            let frame =
                tokio::time::timeout(IO_TIMEOUT, read_frame(&mut reader, u32::MAX as usize))
                    .await
                    .map_err(|_| io::ErrorKind::TimedOut)??;
            if !frame.is_empty() {
                return Ok::<_, io::Error>(Some((frame, reader)));
            }
        }
    });
    SocketLink {
        send: Box::pin(send),
        receive: receive.boxed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa,
        KeyPair,
    };
    use std::{collections::HashMap, net::SocketAddr};

    use gateway_core::{
        lifecycle::{CancellationToken, ConnectionDraining, ConnectionGuard},
        upstream::{ProxySocketBudget, ProxySocketLease, SocketRegistration},
    };

    fn test_issuer() -> CertifiedIssuer<'static, KeyPair> {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
        CertifiedIssuer::self_signed(params, KeyPair::generate().expect("test CA key"))
            .expect("test CA")
    }

    fn fixture_files(issuer: &CertifiedIssuer<'_, KeyPair>) -> RelayTlsFiles {
        let key = KeyPair::generate().expect("test leaf key");
        let mut params =
            CertificateParams::new(vec![GATEWAY_NAME.to_owned()]).expect("test leaf parameters");
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let certificate = params
            .signed_by(&key, issuer)
            .expect("test leaf certificate");
        let mut files = RelayTlsFiles {
            ca: issuer.pem().into_bytes(),
            certificate: certificate.pem().into_bytes(),
            key: key.serialize_pem().into_bytes(),
            digest: [0; 32],
        };
        let mut digest = Sha256::new();
        for bytes in [&files.ca, &files.certificate, &files.key] {
            digest.update((bytes.len() as u64).to_be_bytes());
            digest.update(bytes);
        }
        files.digest = digest.finalize().into();
        files
    }

    fn write_files(directory: &std::path::Path, files: &RelayTlsFiles) {
        std::fs::create_dir_all(directory).expect("create test TLS directory");
        std::fs::write(directory.join("ca.crt"), &files.ca).expect("write test CA");
        std::fs::write(directory.join("tls.crt"), &files.certificate).expect("write test cert");
        std::fs::write(directory.join("tls.key"), &files.key).expect("write test key");
    }

    #[derive(Default)]
    struct TestDirectory(std::sync::RwLock<HashMap<String, SocketAddr>>);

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
        ) -> io::Result<Option<Box<dyn ProxySocketLease>>> {
            Ok(Some(Box::new(TestLease)))
        }
    }

    #[async_trait]
    impl SocketDirectory for TestDirectory {
        async fn set_gateway_address(
            &self,
            instance: &str,
            address: Option<SocketAddr>,
        ) -> io::Result<()> {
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

        async fn publish(&self, _: &str, _: &str) -> io::Result<Box<dyn SocketRegistration>> {
            Ok(Box::new(TestRegistration))
        }

        async fn authorize(&self, _: &str, _: &str) -> io::Result<()> {
            Ok(())
        }

        async fn redeem(&self, _: &str, _: &str, _: &str, _: &str) -> io::Result<()> {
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

    async fn health_round_trip(
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    ) -> io::Result<()> {
        write_frame(stream, TLS_HEALTH_REQUEST).await?;
        let response = read_frame(stream, 64).await?;
        if response.as_ref() == TLS_HEALTH_RESPONSE {
            Ok(())
        } else {
            Err(io::ErrorKind::InvalidData.into())
        }
    }

    async fn serve_health_round_trip(
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    ) -> io::Result<()> {
        let request = read_frame(stream, 64).await?;
        if request.as_ref() != TLS_HEALTH_REQUEST {
            return Err(io::ErrorKind::InvalidData.into());
        }
        write_frame(stream, TLS_HEALTH_RESPONSE).await
    }

    #[test]
    fn should_build_tls_and_report_leaf_identity() {
        let issuer = test_issuer();
        let files = fixture_files(&issuer);
        let tls = build_tls(&files).expect("valid synthetic certificate fixture");
        let leaf = CertificateDer::pem_slice_iter(&files.certificate)
            .next()
            .expect("leaf certificate")
            .expect("valid leaf PEM");
        assert_eq!(
            tls.identity.sha256,
            hex::encode(Sha256::digest(leaf.as_ref()))
        );
        assert!(tls.identity.not_after > chrono::Utc::now().timestamp());
    }

    #[test]
    fn should_keep_active_tls_when_replacement_is_invalid() {
        let issuer = test_issuer();
        let initial_files = fixture_files(&issuer);
        let initial = Arc::new(build_tls(&initial_files).expect("valid fixture"));
        let mut state = TlsState {
            active: initial.clone(),
            rejected_digest: None,
        };
        let mut invalid = fixture_files(&issuer);
        invalid.certificate = b"not a certificate".to_vec();
        invalid.digest = Sha256::digest(&invalid.certificate).into();

        let result = reload_tls_state(&mut state, &invalid);
        assert!(result.is_err());
        assert!(Arc::ptr_eq(&state.active, &initial));
        assert_eq!(state.rejected_digest, Some(invalid.digest));
        assert!(
            reload_tls_state(&mut state, &invalid)
                .expect("rejected snapshot is memoized")
                .is_none()
        );

        let mut recovered = fixture_files(&issuer);
        recovered.digest = [7; 32];
        assert!(
            reload_tls_state(&mut state, &recovered)
                .expect("valid snapshot recovers")
                .is_some()
        );
        assert_eq!(state.active.bundle_digest, recovered.digest);
        assert_eq!(state.rejected_digest, None);
    }

    #[tokio::test]
    async fn should_probe_mutually_and_preserve_in_flight_tls_during_rotation() {
        let issuer = test_issuer();
        let first_files = fixture_files(&issuer);
        let second_files = fixture_files(&issuer);
        let temp = tempfile::tempdir().expect("test TLS root");
        let a_dir = temp.path().join("a");
        let b_dir = temp.path().join("b");
        write_files(&a_dir, &first_files);
        write_files(&b_dir, &first_files);
        let directory = Arc::new(TestDirectory::default());
        let lifecycle = Arc::new(TestLifecycle(CancellationToken::new()));
        let a = SocketRelay::bind(
            GatewayRelayConfig {
                cluster: "test-cluster".into(),
                tls_dir: a_dir.clone(),
                bind: "127.0.0.1:0".parse().expect("bind address"),
                advertise: "127.0.0.1:1".parse().expect("advertise address"),
            },
            "a",
            lifecycle.clone(),
            directory.clone(),
        )
        .await
        .expect("bind A");
        let b = SocketRelay::bind(
            GatewayRelayConfig {
                cluster: "test-cluster".into(),
                tls_dir: b_dir.clone(),
                bind: "127.0.0.1:0".parse().expect("bind address"),
                advertise: "127.0.0.1:1".parse().expect("advertise address"),
            },
            "b",
            lifecycle,
            directory.clone(),
        )
        .await
        .expect("bind B");
        let b_address = b.listener.local_addr().expect("B listener address");
        directory
            .set_gateway_address("b", Some(b_address))
            .await
            .expect("register B");

        let old_tls_a = a.active_tls().expect("A initial TLS");
        let old_tls_b = b.active_tls().expect("B initial TLS");
        let old_server_identity = old_tls_b.identity.sha256.clone();
        let b_for_old = b.clone();
        let old_server = tokio::spawn(async move {
            let (socket, _) = b_for_old
                .listener
                .accept()
                .await
                .expect("accept old connection");
            let mut stream = old_tls_b.acceptor.accept(socket).await.expect("old mTLS");
            let peer = peer_certificate_identity(stream.get_ref().1.peer_certificates())
                .expect("old client certificate");
            serve_health_round_trip(&mut stream)
                .await
                .expect("old health round trip");
            serve_health_round_trip(&mut stream)
                .await
                .expect("old connection survives rotation");
            peer
        });
        let tcp = TcpStream::connect(b_address)
            .await
            .expect("connect old relay");
        let name = GATEWAY_NAME.try_into().expect("server name");
        let mut old_client = old_tls_a
            .connector
            .connect(name, tcp)
            .await
            .expect("old mTLS client");
        let old_peer = peer_certificate_identity(old_client.get_ref().1.peer_certificates())
            .expect("old server certificate");
        health_round_trip(&mut old_client)
            .await
            .expect("initial old health round trip");

        write_files(&a_dir, &second_files);
        write_files(&b_dir, &second_files);
        assert!(a.reload_tls().expect("reload A"));
        assert!(b.reload_tls().expect("reload B"));
        health_round_trip(&mut old_client)
            .await
            .expect("established connection still works after rotation");
        let old_client_identity = old_tls_a.identity.sha256.clone();
        assert_eq!(old_client_identity, old_peer.sha256);
        assert_eq!(
            old_server.await.expect("old server result").sha256,
            old_client_identity
        );

        let new_tls_a = a.active_tls().expect("A new TLS");
        let new_tls_b = b.active_tls().expect("B new TLS");
        assert_ne!(new_tls_a.identity.sha256, old_client_identity);
        let expected_new_server = new_tls_b.identity.sha256.clone();
        let b_for_new = b.clone();
        let expected_new_peer = new_tls_a.identity.sha256.clone();
        let new_server = tokio::spawn(async move {
            let (socket, _) = b_for_new
                .listener
                .accept()
                .await
                .expect("accept new connection");
            let mut stream = new_tls_b.acceptor.accept(socket).await.expect("new mTLS");
            let peer = peer_certificate_identity(stream.get_ref().1.peer_certificates())
                .expect("new client certificate");
            let request = read_frame(&mut stream, 64).await.expect("health request");
            assert_eq!(request.as_ref(), TLS_HEALTH_REQUEST);
            write_frame(&mut stream, TLS_HEALTH_RESPONSE)
                .await
                .expect("health response");
            peer
        });
        let (new_client_identity, new_peer_identity) =
            a.probe_peer_once("b").await.expect("new mutual TLS probe");
        assert_eq!(new_client_identity.sha256, expected_new_peer);
        assert_eq!(new_peer_identity.sha256, expected_new_server);
        assert_eq!(
            new_server.await.expect("new server result").sha256,
            expected_new_peer
        );
        assert_ne!(old_server_identity, expected_new_server);
    }
}
