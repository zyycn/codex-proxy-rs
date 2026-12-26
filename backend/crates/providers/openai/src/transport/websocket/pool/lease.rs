//! WebSocket 连接池 reservation、handoff 与 lease 生命周期

use tokio::{sync::watch, time::Instant};
use tokio_util::{
    sync::CancellationToken,
    task::{TaskTracker, task_tracker::TaskTrackerToken},
};
use uuid::Uuid;

use super::super::progress::OpeningProgress;
use super::state::{CodexWebSocketPoolKey, PooledWebSocketConnection, WebSocketPoolReservation};
use super::{CodexWebSocketPool, WebSocketPoolBypassReason};
use crate::transport::websocket::pump::WebSocketConnectionObservation;

pub(crate) enum WebSocketPoolAcquire {
    Reused {
        connection: Box<PooledWebSocketConnection>,
        lease: WebSocketPoolLease,
    },
    Connect(WebSocketPoolConnectLease),
    Wait(WebSocketPoolConnectWaiter),
    ContinuationLost(WebSocketConnectionObservation),
    Bypass(WebSocketPoolBypassReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebSocketPoolConnectOutcome {
    Pending,
    Ready,
    Failed,
}

pub(crate) struct WebSocketPoolConnectWaiter {
    pub(super) receiver: watch::Receiver<WebSocketPoolConnectOutcome>,
    pub(in crate::transport::websocket) progress: OpeningProgress,
}

impl WebSocketPoolConnectWaiter {
    pub(crate) async fn wait(mut self) -> WebSocketPoolConnectOutcome {
        loop {
            let outcome = *self.receiver.borrow_and_update();
            if outcome != WebSocketPoolConnectOutcome::Pending {
                return outcome;
            }
            if self.receiver.changed().await.is_err() {
                return WebSocketPoolConnectOutcome::Failed;
            }
        }
    }
}

pub(crate) struct WebSocketPoolConnectLease {
    pool: CodexWebSocketPool,
    key: CodexWebSocketPoolKey,
    pub(super) id: Uuid,
    pub(in crate::transport::websocket) progress: OpeningProgress,
    pub(super) outcome: watch::Sender<WebSocketPoolConnectOutcome>,
    pub(super) cancellation: CancellationToken,
    // slot 分配时即注册，封闭 acquire 与后台 task spawn 之间的 shutdown 竞态
    _task_registration: TaskTrackerToken,
    _connect_permit: super::capacity::ConnectPermit,
    proxy_permit: Option<super::ProxyConnectionPermit>,
    armed: bool,
}

impl WebSocketPoolConnectLease {
    pub(super) fn reserve(
        pool: CodexWebSocketPool,
        key: CodexWebSocketPoolKey,
        connect_permit: super::capacity::ConnectPermit,
        proxy_permit: Option<super::ProxyConnectionPermit>,
    ) -> Self {
        let (outcome, _) = watch::channel(WebSocketPoolConnectOutcome::Pending);
        let cancellation = pool.shutdown.child_token();
        let task_registration = pool.tasks.token();
        Self {
            pool,
            key,
            id: Uuid::new_v4(),
            progress: OpeningProgress::new(),
            outcome,
            cancellation,
            _task_registration: task_registration,
            _connect_permit: connect_permit,
            proxy_permit,
            armed: true,
        }
    }

    pub(crate) fn key(&self) -> &CodexWebSocketPoolKey {
        &self.key
    }

    pub(crate) fn take_proxy_permit(&mut self) -> Option<super::ProxyConnectionPermit> {
        self.proxy_permit.take()
    }

    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    pub(crate) async fn connected_reserved(
        mut self,
        mut connection: PooledWebSocketConnection,
    ) -> Result<(Box<PooledWebSocketConnection>, WebSocketPoolLease), Box<PooledWebSocketConnection>>
    {
        connection.lifetime = self.pool.config.into();
        let result = self
            .pool
            .finish_connect_reserved(&self.key, self.id, connection)
            .await;
        let outcome = if result.is_ok() {
            WebSocketPoolConnectOutcome::Ready
        } else {
            WebSocketPoolConnectOutcome::Failed
        };
        self.outcome.send_replace(outcome);
        self.armed = false;
        result
    }

    pub(crate) async fn failed(mut self) {
        self.cancellation.cancel();
        // 先唤醒共享等待者，pool mutex 清理不得延迟前台 transport 决策
        self.outcome
            .send_replace(WebSocketPoolConnectOutcome::Failed);
        self.pool.fail_connect(&self.key, self.id).await;
        self.armed = false;
    }
}

impl Drop for WebSocketPoolConnectLease {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.cancellation.cancel();
        self.outcome
            .send_replace(WebSocketPoolConnectOutcome::Failed);
        self.pool.fail_connect_now(&self.key, self.id);
    }
}

pub(crate) struct WebSocketPoolLease {
    pool: CodexWebSocketPool,
    key: CodexWebSocketPoolKey,
    pub(super) reservation: WebSocketPoolReservation,
    _task_registration: TaskTrackerToken,
    armed: bool,
}

impl WebSocketPoolLease {
    pub(super) fn reserve(
        pool: CodexWebSocketPool,
        key: CodexWebSocketPoolKey,
        latest_response_id: Option<&str>,
        max_age: std::time::Duration,
    ) -> Self {
        let task_registration = pool.tasks.token();
        Self {
            pool,
            key,
            reservation: WebSocketPoolReservation {
                id: Uuid::new_v4(),
                reserved_at: Instant::now(),
                max_age,
                latest_response_id: latest_response_id.map(str::to_string),
            },
            _task_registration: task_registration,
            armed: true,
        }
    }

    pub(crate) fn stream_task_context(&self) -> (TaskTracker, CancellationToken) {
        (self.pool.tasks.clone(), self.pool.shutdown.clone())
    }

    pub(in crate::transport::websocket) fn next_location(
        &self,
        connection: Uuid,
    ) -> Option<crate::transport::protocol::responses::SocketLocation> {
        self.pool.relay.as_ref().map(|relay| {
            crate::transport::protocol::responses::SocketLocation {
                instance: relay.instance_id().to_owned(),
                connection: connection.to_string(),
                generation: Uuid::new_v4().to_string(),
            }
        })
    }

    pub(crate) async fn put(mut self, mut connection: PooledWebSocketConnection) {
        if let Some(relay) = self.pool.relay.as_ref()
            && let Some(location) = connection.websocket.next_location.take()
            && connection.continuation.latest_response_id().is_some()
        {
            match tokio::time::timeout(
                std::time::Duration::from_secs(2),
                relay
                    .directory()
                    .publish(&location.connection, &location.generation),
            )
            .await
            {
                Ok(Ok(registration)) => {
                    let websocket = &mut connection.websocket;
                    if let Some(previous) = websocket.registration.replace(registration)
                        && websocket.location.as_ref().is_some_and(|old| {
                            old.instance == location.instance
                                && old.connection == location.connection
                                && old.generation != location.generation
                        })
                    {
                        previous.superseded();
                    }
                    websocket.location = Some(location);
                }
                _ => {
                    // 终态已经产生，目录写入失败只关闭原连接，不重复推理
                    connection.websocket.abort_and_wait().await;
                    return;
                }
            }
        }

        self.pool
            .put_reserved(&self.key, self.reservation.id, connection)
            .await;
        self.armed = false;
    }

    pub(crate) async fn discard_with_observation(
        mut self,
        observation: WebSocketConnectionObservation,
    ) {
        self.pool
            .discard_reserved_with_observation(&self.key, self.reservation.id, observation);
        self.armed = false;
    }
}

impl Drop for WebSocketPoolLease {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.pool
            .discard_reserved_now(&self.key, self.reservation.id);
    }
}
