//! Gateway 间的单次委托，由 CPR 或服务网格提供双向 TLS，统一核销一次性授权

mod pair;
mod tls;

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
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, Semaphore},
};

use self::tls::NativeTls;
use crate::config::GatewayRelayConfig;

const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const KEEP_ALIVE: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HELLO: usize = 256 * 1024;
const TLS_HEALTH_REQUEST: &[u8] = b"CPR-RELAY-TLS-HEALTH-v1";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(2);

pub struct SocketRelay {
    cluster: String,
    instance: String,
    advertise: SocketAddr,
    directory: Arc<dyn SocketDirectory>,
    listener: TcpListener,
    tls: Option<NativeTls>,
    lifecycle: Arc<dyn ConnectionLifecycle>,
    pair: pair::Window,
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
    pub async fn bind(
        config: GatewayRelayConfig,
        instance: &str,
        lifecycle: Arc<dyn ConnectionLifecycle>,
        directory: Arc<dyn SocketDirectory>,
    ) -> io::Result<Arc<Self>> {
        let tls = match config.tls_dir {
            Some(dir) => Some(NativeTls::load(dir, instance).await?),
            None => None,
        };
        Ok(Arc::new(Self {
            cluster: config.cluster,
            instance: instance.to_owned(),
            advertise: config.advertise,
            directory,
            listener: TcpListener::bind(config.bind).await?,
            pair: pair::Window::new(),
            tls,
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
            let serve = self.serve_connections(owner);
            if let Some(tls) = &self.tls {
                tokio::select! {
                    biased;
                    () = drain.cancelled() => {},
                    () = self.watch_tls(tls) => {},
                    () = serve => {},
                }
            } else {
                drain
                    .run_until_cancelled(async {
                        tokio::join!(serve, self.check_pair());
                    })
                    .await;
            }
        });
    }

    async fn serve_connections(self: &Arc<Self>, owner: Arc<dyn SocketOwner>) {
        // 仅约束未完成认证的并行握手，已获准的在途委托受原请求预算管理
        let handshakes = Arc::new(Semaphore::new(128));
        loop {
            let Ok((socket, _)) = self.listener.accept().await else {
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
    }

    async fn accept(&self, socket: TcpStream) -> io::Result<Option<(Authorization, SocketLink)>> {
        socket.set_nodelay(true)?;
        if let Some(tls) = &self.tls {
            let mut stream = tls.accept(socket).await?;
            let header = read_frame(&mut stream, MAX_HELLO).await?;
            if header.as_ref() == TLS_HEALTH_REQUEST {
                // 地址可能被新进程复用，探测方还需确认实例身份
                write_frame(&mut stream, self.instance.as_bytes()).await?;
                return Ok(None);
            }
            let delegation = self.accept_delegation(stream, header).await?;
            tls.remember_peer(&delegation.0.source);
            Ok(Some(delegation))
        } else {
            let mut stream = socket;
            let header = read_frame(&mut stream, MAX_HELLO).await?;
            if let Some(payload) = header.strip_prefix(pair::PREFIX) {
                self.answer_pair(&mut stream, payload).await?;
                return Ok(None);
            }
            self.accept_delegation(stream, header).await.map(Some)
        }
    }

    async fn accept_delegation(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        header: Bytes,
    ) -> io::Result<(Authorization, SocketLink)> {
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
        // 核销成功后再启动保活，避免被拒的委托留下后台任务
        Ok((auth, link(stream)))
    }

    async fn send_delegation(
        &self,
        mut stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        attempt: &str,
        header: &[u8],
    ) -> io::Result<SocketLink> {
        self.directory
            .authorize(attempt, &hex::encode(Sha256::digest(header)))
            .await?;
        write_frame(&mut stream, header).await?;
        Ok(link(stream))
    }

    // 文件系统和远端探测都可能变慢，不能拖住地址续期
    async fn watch_tls(&self, tls: &NativeTls) {
        let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        let mut last_error = None;
        loop {
            tick.tick().await;
            let changed = match tls.reload(&self.instance).await {
                Ok(changed) => {
                    last_error = None;
                    changed
                }
                Err(error) => {
                    // 同一阶段持续失败时只告警一次，下一轮仍会尝试加载尚未生效的证书
                    let stage = error.to_string();
                    if last_error.as_ref() != Some(&stage) {
                        tracing::warn!(instance = %self.instance, %stage, "中继证书更新失败，保留上次加载的配置");
                        last_error = Some(stage);
                    }
                    continue;
                }
            };
            if changed && let Some(peer) = tls.last_peer() {
                let result = tokio::time::timeout(HEARTBEAT_TIMEOUT, self.probe_peer(tls, &peer))
                    .await
                    .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
                if let Err(error) = result {
                    tracing::warn!(instance = %self.instance, %peer, probe = "failure", error_kind = ?error.kind(), "中继换证后对端探活失败");
                }
            }
        }
    }

    async fn probe_peer(&self, tls: &NativeTls, target: &str) -> io::Result<()> {
        let address = self
            .directory
            .gateway_address(target)
            .await
            .ok_or(io::ErrorKind::NotConnected)?;
        let tcp = TcpStream::connect(address).await?;
        tcp.set_nodelay(true)?;
        let mut stream = tls.connect_probe(tcp).await?;
        write_frame(&mut stream, TLS_HEALTH_REQUEST).await?;
        if read_frame(&mut stream, target.len()).await?.as_ref() != target.as_bytes() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        tracing::info!(instance = %self.instance, peer = %target, probe = "success",
            handshake = ?stream.get_ref().1.handshake_kind(), "中继换证后对端探活成功");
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
            let mut was_valid = true;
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
                let tls_ready = relay.tls.as_ref().is_none_or(NativeTls::is_valid);
                if was_valid && !tls_ready {
                    tracing::warn!(instance = %relay.instance, "中继证书链已失效，暂停登记网关地址");
                }
                was_valid = tls_ready;
                let address = (ready && tls_ready && !relay.lifecycle.is_draining())
                    .then_some(relay.advertise);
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
            if let Some(tls) = &self.tls {
                let stream = tls.connect(tcp).await?;
                let link = self.send_delegation(stream, attempt, &header).await?;
                tls.remember_peer(target);
                Ok(link)
            } else {
                self.send_delegation(tcp, attempt, &header).await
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
