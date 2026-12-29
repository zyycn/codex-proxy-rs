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
    client::{WebPkiServerVerifier, danger::ServerCertVerifier},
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
            if error.stage != "certificate_not_yet_valid" {
                state.rejected_digest = Some(files.digest);
            }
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
    if now < identity.not_before {
        return Err(TlsBuildError {
            stage: "certificate_not_yet_valid",
        });
    }
    if now >= identity.not_after {
        return Err(TlsBuildError {
            stage: "leaf_certificate_expired",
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
    let server_verifier =
        WebPkiServerVerifier::builder_with_provider(roots.clone(), provider.clone())
            .build()
            .map_err(|_| TlsBuildError {
                stage: "invalid_server_verifier",
            })?;
    let server_name = GATEWAY_NAME.try_into().map_err(|_| TlsBuildError {
        stage: "invalid_gateway_server_name",
    })?;
    server_verifier
        .verify_server_cert(
            leaf,
            &cert[1..],
            &server_name,
            &[],
            rustls::pki_types::UnixTime::now(),
        )
        .map_err(|error| TlsBuildError {
            stage: if certificate_not_yet_valid(&error) {
                "certificate_not_yet_valid"
            } else {
                "invalid_server_certificate"
            },
        })?;
    let client_verifier =
        WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
            .build()
            .map_err(|_| TlsBuildError {
                stage: "invalid_client_verifier",
            })?;
    client_verifier
        .verify_client_cert(leaf, &cert[1..], rustls::pki_types::UnixTime::now())
        .map_err(|error| TlsBuildError {
            stage: if certificate_not_yet_valid(&error) {
                "certificate_not_yet_valid"
            } else {
                "invalid_client_certificate"
            },
        })?;
    let server = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| TlsBuildError {
            stage: "invalid_tls_versions",
        })?
        .with_client_cert_verifier(client_verifier)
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

fn certificate_not_yet_valid(error: &rustls::Error) -> bool {
    matches!(
        error,
        rustls::Error::InvalidCertificate(
            rustls::CertificateError::NotValidYet
                | rustls::CertificateError::NotValidYetContext { .. }
        )
    )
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
