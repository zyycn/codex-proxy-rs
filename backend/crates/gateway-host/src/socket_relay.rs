//! Gateway 之间的单次委托，独立监听、双向 TLS 和一次性授权

use std::{io, net::SocketAddr, sync::Arc, time::Duration};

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

pub struct SocketRelay {
    cluster: String,
    instance: String,
    advertise: SocketAddr,
    directory: Arc<dyn SocketDirectory>,
    listener: TcpListener,
    acceptor: Option<TlsAcceptor>,
    connector: Option<TlsConnector>,
    lifecycle: Arc<dyn ConnectionLifecycle>,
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
        let (acceptor, connector) = build_tls(config.tls_dir)?;
        Ok(Arc::new(Self {
            cluster: config.cluster,
            instance: instance.to_owned(),
            advertise: config.advertise,
            directory,
            listener: TcpListener::bind(config.bind).await?,
            acceptor,
            connector,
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
                    let Ok(Ok((auth, link))) =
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

    async fn accept(&self, socket: TcpStream) -> io::Result<(Authorization, SocketLink)> {
        socket.set_nodelay(true)?;
        let (header, link) = if let Some(acceptor) = &self.acceptor {
            let mut stream = acceptor.accept(socket).await?;
            let header = read_frame(&mut stream, MAX_HELLO).await?;
            (header, link(stream))
        } else {
            let mut stream = socket;
            let header = read_frame(&mut stream, MAX_HELLO).await?;
            (header, link(stream))
        };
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
        Ok((auth, link))
    }
}

fn build_tls(
    dir: Option<std::path::PathBuf>,
) -> io::Result<(Option<TlsAcceptor>, Option<TlsConnector>)> {
    let Some(dir) = dir else {
        return Ok((None, None));
    };
    let certificates = |file: &str| -> io::Result<Vec<_>> {
        CertificateDer::pem_file_iter(dir.join(file))
            .map_err(io::Error::other)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(io::Error::other)
    };
    let mut roots = RootCertStore::empty();
    for certificate in certificates("ca.crt")? {
        roots.add(certificate).map_err(io::Error::other)?;
    }
    let roots = Arc::new(roots);
    let cert = certificates("tls.crt")?;
    let key = PrivateKeyDer::from_pem_file(dir.join("tls.key")).map_err(io::Error::other)?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
        .build()
        .map_err(io::Error::other)?;
    let server = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(cert.clone(), key.clone_key())
        .map_err(io::Error::other)?;
    let client = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_client_auth_cert(cert, key)
        .map_err(io::Error::other)?;
    Ok((
        Some(TlsAcceptor::from(Arc::new(server))),
        Some(TlsConnector::from(Arc::new(client))),
    ))
}

#[cfg(test)]
mod tests {
    use super::{Authorization, SocketRelay, build_tls, write_frame};
    use async_trait::async_trait;
    use gateway_core::{
        lifecycle::CancellationToken,
        upstream::{ProxySocketBudget, ProxySocketLease, SocketDirectory, SocketRegistration},
    };
    use sha2::{Digest, Sha256};
    use std::{
        io,
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };
    use tokio::net::{TcpListener, TcpStream};

    struct Registration;

    impl SocketRegistration for Registration {
        fn superseded(self: Box<Self>) {}
    }

    struct ReplayDirectory {
        expected_scope: String,
        redeemed: AtomicBool,
    }

    #[async_trait]
    impl ProxySocketBudget for ReplayDirectory {
        async fn acquire_proxy(
            &self,
            _: &str,
            _: usize,
        ) -> std::io::Result<Option<Box<dyn ProxySocketLease>>> {
            Ok(None)
        }
    }

    #[async_trait]
    impl SocketDirectory for ReplayDirectory {
        async fn set_gateway_address(&self, _: &str, _: Option<SocketAddr>) -> std::io::Result<()> {
            Ok(())
        }

        async fn gateway_address(&self, instance: &str) -> Option<SocketAddr> {
            (instance == "gateway-b").then_some("127.0.0.1:8443".parse().unwrap())
        }

        async fn publish(&self, _: &str, _: &str) -> std::io::Result<Box<dyn SocketRegistration>> {
            Ok(Box::new(Registration))
        }

        async fn authorize(&self, _: &str, _: &str) -> std::io::Result<()> {
            Ok(())
        }

        async fn redeem(
            &self,
            attempt: &str,
            scope: &str,
            socket: &str,
            generation: &str,
        ) -> std::io::Result<()> {
            if attempt != "attempt-1"
                || scope != self.expected_scope
                || socket != "socket-1"
                || generation != "generation-1"
                || self.redeemed.swap(true, Ordering::SeqCst)
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        }
    }

    fn socket_relay(listener: TcpListener, directory: Arc<ReplayDirectory>) -> SocketRelay {
        SocketRelay {
            cluster: "cluster-1".to_owned(),
            instance: "gateway-a".to_owned(),
            advertise: listener.local_addr().unwrap(),
            directory,
            listener,
            acceptor: None,
            connector: None,
            lifecycle: Arc::new(crate::serve::ConnectionTracker::new(
                CancellationToken::new(),
            )),
        }
    }

    async fn accept_authorization(
        relay: &SocketRelay,
        listener: &TcpListener,
        header: &[u8],
    ) -> std::io::Result<()> {
        let address = listener.local_addr()?;
        let mut client = TcpStream::connect(address).await?;
        let (server, _) = listener.accept().await?;
        write_frame(&mut client, header).await?;
        let (authorization, link) = relay.accept(server).await?;
        assert_eq!(authorization.attempt, "attempt-1");
        drop(link);
        Ok(())
    }

    #[test]
    fn mesh_mode_builds_without_certificate_files_and_native_mode_fails_closed() {
        let (acceptor, connector) = build_tls(None).expect("mesh mode has no CPR TLS layer");
        assert!(acceptor.is_none());
        assert!(connector.is_none());

        let missing =
            std::env::temp_dir().join(format!("cpr-relay-missing-tls-{}", uuid::Uuid::new_v4()));
        assert!(build_tls(Some(missing)).is_err());
    }

    #[tokio::test]
    async fn mesh_relay_rejects_a_second_redemption_of_the_same_delegation() {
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
        let header = serde_json::to_vec(&authorization).unwrap();
        let scope = hex::encode(Sha256::digest(&header));
        let directory = Arc::new(ReplayDirectory {
            expected_scope: scope,
            redeemed: AtomicBool::new(false),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = socket_relay(listener, directory);

        accept_authorization(&relay, &relay.listener, &header)
            .await
            .expect("first authorized delegation is accepted");
        let error = accept_authorization(&relay, &relay.listener, &header)
            .await
            .expect_err("replayed delegation is rejected");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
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
                let checks = join_all(self.probes.iter().map(|probe| probe.check()));
                let ready = tokio::time::timeout(HEARTBEAT_TIMEOUT, checks)
                    .await
                    .is_ok_and(|states| {
                        states
                            .iter()
                            .all(|state| matches!(state, HealthState::Healthy))
                    });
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
            let tcp = TcpStream::connect(address).await?;
            tcp.set_nodelay(true)?;
            let scope_hash = hex::encode(Sha256::digest(&header));
            if let Some(connector) = &self.connector {
                let name = GATEWAY_NAME.try_into().map_err(io::Error::other)?;
                let mut stream = connector.connect(name, tcp).await?;
                self.directory.authorize(attempt, &scope_hash).await?;
                write_frame(&mut stream, &header).await?;
                Ok(link(stream))
            } else {
                let mut stream = tcp;
                self.directory.authorize(attempt, &scope_hash).await?;
                write_frame(&mut stream, &header).await?;
                Ok(link(stream))
            }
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
