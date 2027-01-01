//! 插件 RPC 会话的握手、对外调用、准入和进程关闭协调

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use bytes::Bytes;
use gateway_host::process::{ProcessSpec, ProcessStartError, ProcessSupervisor};
use gateway_plugin_sdk::{
    CallBudgetSource, CallContext, Frame, Handshake, Message, PROTOCOL_VERSION,
    ResolvedCallBudgets, Stage,
    client::{CallDeadline, CallTransport, PreparedCall, write_frame},
};
use tokio::{
    io::{BufReader, BufWriter},
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, mpsc},
};

use super::{
    CallbackHandler, RpcError, RpcLimits, RpcReply, RpcSessionDiagnostic, RpcSessionLifecycle,
    RpcSessionLoad, RpcStream, Shared, dispatch,
    stream::StreamIngress,
    writer::{CallBudget, QueuedCall},
};
use crate::PreparedPackage;

fn invalid_frame(source: gateway_plugin_sdk::FrameError) -> RpcError {
    RpcError::Context(Some(gateway_core::error::ErrorSource::new(source)))
}

pub struct RpcSession {
    shared: Arc<Shared>,
    handshake: Handshake,
    version: String,
    budgets: ResolvedCallBudgets,
    data: mpsc::Sender<QueuedCall>,
    data_bytes: CallBudget,
    reassembly: Arc<Semaphore>,
    slots: Arc<Semaphore>,
    next_call: AsyncMutex<u64>,
    limits: RpcLimits,
    callbacks: Arc<dyn CallbackHandler>,
    _lifecycle: Option<RpcSessionLifecycle>,
    barrier: Option<super::barrier::InstanceBarrier>,
}

impl RpcSession {
    pub(crate) fn decode_response<T: serde::de::DeserializeOwned>(
        &self,
        stage: Stage,
        value: serde_json::Value,
    ) -> Result<T, RpcError> {
        serde_json::from_value(value).map_err(|source| {
            RpcError::InvalidResponse(stage, Some(gateway_core::error::ErrorSource::new(source)))
        })
    }
}

impl RpcSession {
    pub(crate) fn with_barrier(
        mut self,
        store: Arc<dyn gateway_admin::ports::plugins::PluginStateStore>,
        revision: gateway_admin::model::Revision,
        stateful: bool,
    ) -> Self {
        self.barrier = Some(super::barrier::InstanceBarrier::new(
            store, revision, stateful,
        ));
        self
    }

    /// 对端实际确认的传输分片大小，0 表示完整帧
    pub const fn call_chunk_bytes(&self) -> usize {
        self.limits.call_chunk_bytes
    }

    pub fn budget(&self, stage: Stage) -> Duration {
        self.budgets.budget(stage)
    }

    #[must_use]
    pub(crate) fn budget_source(&self, stage: Stage) -> CallBudgetSource {
        self.budgets.source(stage)
    }

    /// 替换维护任务前确认旧调用已取消或所属进程退出
    pub(crate) async fn settle_cancellations(&self) {
        self.shared.settle_cancellations().await;
    }

    pub async fn start(
        package: Arc<PreparedPackage>,
        handshake: Handshake,
        limits: RpcLimits,
        processes: &ProcessSupervisor,
        callbacks: Arc<dyn CallbackHandler>,
    ) -> Result<Self, RpcError> {
        Self::start_inner(package, handshake, limits, processes, callbacks, None).await
    }

    pub(crate) async fn start_supervised(
        package: Arc<PreparedPackage>,
        handshake: Handshake,
        limits: RpcLimits,
        processes: &ProcessSupervisor,
        callbacks: Arc<dyn CallbackHandler>,
        lifecycle: RpcSessionLifecycle,
    ) -> Result<Self, RpcError> {
        Self::start_inner(
            package,
            handshake,
            limits,
            processes,
            callbacks,
            Some(lifecycle),
        )
        .await
    }

    async fn start_inner(
        package: Arc<PreparedPackage>,
        handshake: Handshake,
        limits: RpcLimits,
        processes: &ProcessSupervisor,
        callbacks: Arc<dyn CallbackHandler>,
        lifecycle: Option<RpcSessionLifecycle>,
    ) -> Result<Self, RpcError> {
        if limits.maximum_calls == 0
            || limits.maximum_calls > 256
            || limits.maximum_executing_calls == 0
            || limits.maximum_executing_calls > 256
            || limits.maximum_queued_calls > 256
            || !(1..=Semaphore::MAX_PERMITS).contains(&limits.maximum_reassembly_bytes)
            || limits.maximum_queue_timeout.is_zero()
            || limits.maximum_callbacks == 0
            || limits.maximum_callbacks > 512
            || limits.maximum_buffered_body_bytes < 1024
            || limits.maximum_buffered_body_bytes > 16 * 1024 * 1024
            || !(1..=16 * 1024 * 1024).contains(&limits.maximum_observer_queue_bytes)
            || !(1..=Semaphore::MAX_PERMITS.min(u32::MAX as usize))
                .contains(&limits.maximum_queued_payload_bytes)
            || limits.handshake_timeout.is_zero()
        {
            return Err(RpcError::Context(None));
        }
        let manifest = package.package().manifest();
        let version = manifest.version.to_string();
        let plugin_id = manifest.plugin_id().map_err(|source| {
            RpcError::Handshake(Some(gateway_core::error::ErrorSource::new(source)))
        })?;
        if handshake.protocol_version != PROTOCOL_VERSION
            || manifest
                .package
                .as_ref()
                .map(|package| package.protocol_version)
                != Some(handshake.protocol_version)
            || handshake.plugin_id != plugin_id
            || handshake.artifact_sha256 != package.package().digest()
            || handshake.contributes != manifest.contributes
            || handshake.instance_id.is_empty()
            || handshake.incarnation.is_empty()
            || handshake.generation == 0
        {
            return Err(RpcError::Handshake(None));
        }
        let deadline = tokio::time::Instant::now() + limits.handshake_timeout;
        let offer = CallTransport::new(limits.call_chunk_bytes).ok_or(RpcError::Context(None))?;
        let chunk = limits.call_chunk_bytes.to_string();
        let env = [(CallTransport::ENV, chunk.as_str())];
        let process = loop {
            match processes.spawn_with_env(
                ProcessSpec {
                    executable: package.executable().to_owned(),
                    directory: package.directory().to_owned(),
                    maximum_stderr_bytes: limits.maximum_stderr_bytes,
                },
                if limits.call_chunk_bytes == 0 {
                    &[]
                } else {
                    &env
                },
            ) {
                Ok(process) => break process,
                Err(
                    error @ ProcessStartError::Spawn {
                        kind: std::io::ErrorKind::ExecutableFileBusy,
                        ..
                    },
                ) => {
                    // Unix 并发 fork 可能短暂继承解包时的写句柄（rust-lang/rust#114554）
                    // 仅重试尚未执行的文件忙错误，并与握手共享启动期限
                    let retry_at = tokio::time::Instant::now() + Duration::from_millis(10);
                    if retry_at >= deadline {
                        return Err(RpcError::Start(error));
                    }
                    tokio::time::sleep_until(retry_at).await;
                }
                Err(error) => return Err(RpcError::Start(error)),
            }
        };
        let gateway_host::process::ProcessConnection {
            input,
            output,
            control: process,
        } = process;
        // 握手和读写循环共用缓冲区，逐帧刷新并保留 Ready 后预读的数据
        let mut input = BufWriter::new(input);
        let mut output = BufReader::new(output);
        let ready = tokio::time::timeout_at(deadline, async {
            write_frame(
                &mut input,
                &Frame::control(Message::Hello {
                    handshake: handshake.clone(),
                }),
            )
            .await
            .map_err(|source| {
                RpcError::Handshake(Some(gateway_core::error::ErrorSource::new(source)))
            })?;
            let (reply, transport) = offer.read_ready(&mut output).await.map_err(|source| {
                RpcError::Handshake(Some(gateway_core::error::ErrorSource::new(source)))
            })?;
            match reply.message {
                Message::Ready {
                    protocol_version,
                    incarnation,
                    call_budgets,
                } if protocol_version == handshake.protocol_version
                    && incarnation == handshake.incarnation
                    && reply.payload.is_empty() =>
                {
                    ResolvedCallBudgets::resolve(&call_budgets)
                        .map(|budgets| (budgets, transport))
                        .map_err(RpcError::Budget)
                }
                _ => Err(RpcError::Handshake(None)),
            }
        })
        .await
        .map_err(|_| RpcError::Timeout)
        .and_then(|result| result);
        let (budgets, transport) = match ready {
            Ok(budgets) => budgets,
            Err(error) => {
                if let Some(lifecycle) = &lifecycle {
                    // 只有 Ready 之后的存活才可复位预算；长时间卡在握手不等于稳定运行
                    lifecycle.fail(Duration::ZERO);
                }
                process.stop();
                process.exited().await;
                return Err(error);
            }
        };
        let limits = RpcLimits {
            call_chunk_bytes: transport.chunk_bytes(),
            ..limits
        };
        let data_bytes = CallBudget::new(limits)?;
        let (data, data_receiver) = mpsc::channel(limits.maximum_calls);
        let (control, control_receiver) =
            mpsc::channel(limits.maximum_callbacks + 2 * limits.maximum_calls + 8);
        let shared = Arc::new(Shared::new(
            limits,
            process,
            control,
            lifecycle
                .as_ref()
                .map(|lifecycle| Arc::clone(&lifecycle.failure)),
        ));
        dispatch::start(
            input,
            output,
            data_receiver,
            control_receiver,
            transport,
            Arc::clone(&shared),
            callbacks.clone(),
        );
        let monitor = Arc::clone(&shared);
        // 进程只需要私有目录，注册完成后即可释放归档和解包字节
        let directory = package.directory_lease();
        let instance_id = handshake.instance_id.clone();
        tokio::spawn(async move {
            let reason = monitor.process.exited().await;
            if !monitor.expected_stop.load(Ordering::Acquire) {
                tracing::warn!(instance_id, exit = ?reason, "插件进程意外停止");
            }
            monitor.fail(RpcError::Closed(None));
            // 等进程退出后再回收其文件，避免 Windows 上删除正在执行的制品
            drop(directory);
        });
        Ok(Self {
            shared,
            handshake,
            version,
            budgets,
            data,
            data_bytes,
            reassembly: Arc::new(Semaphore::new(limits.maximum_reassembly_bytes)),
            slots: Arc::new(Semaphore::new(limits.maximum_calls)),
            next_call: AsyncMutex::new(1),
            limits,
            callbacks,
            _lifecycle: lifecycle,
            barrier: None,
        })
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.shared.failure_diagnostic().is_none()
    }

    pub(crate) fn load(&self) -> RpcSessionLoad {
        self.shared
            .load(self.limits, self.slots.available_permits())
    }

    /// 仅返回稳定分类与固定文案，绝不展开插件 fault、stderr 或请求内容
    pub(crate) fn diagnostic(&self) -> RpcSessionDiagnostic {
        if let Some((code, message)) = self.shared.failure_diagnostic() {
            return RpcSessionDiagnostic::Failed { code, message };
        }
        if self.slots.is_closed() {
            RpcSessionDiagnostic::Quiescing
        } else {
            RpcSessionDiagnostic::Ready
        }
    }

    #[must_use]
    pub fn context(&self, stage: gateway_plugin_sdk::Stage, timeout: Duration) -> CallContext {
        // 调用方可以传入更短的外部剩余期限，不能扩大实例已协商的阶段预算
        let timeout = timeout.min(self.budget(stage));
        CallContext {
            request: None,
            call_id: 0,
            instance_id: self.handshake.instance_id.clone(),
            generation: self.handshake.generation,
            incarnation: self.handshake.incarnation.clone(),
            stage,
            timeout_ms: timeout.as_millis().min(u128::from(u64::MAX)) as u64,
            resource_stream: false,
            resource_scope_id: uuid::Uuid::new_v4().to_string(),
            request_id: None,
            attempt_id: None,
            account_id: None,
            credential_revision: None,
        }
    }

    fn call_timeout(&self, method: &str, context: &CallContext) -> Result<Duration, RpcError> {
        if context.instance_id != self.handshake.instance_id
            || context.generation != self.handshake.generation
            || context.incarnation != self.handshake.incarnation
            || context.timeout_ms == 0
            || Duration::from_millis(context.timeout_ms) > self.budget(context.stage)
            || method.is_empty()
            || method.len() > 128
        {
            return Err(RpcError::Context(None));
        }
        Ok(Duration::from_millis(context.timeout_ms))
    }

    async fn send_call(
        &self,
        method: &str,
        context: CallContext,
        params: serde_json::Value,
        payload: Bytes,
        stream: Option<StreamIngress>,
    ) -> Result<CompletedCall, RpcError> {
        let mut trace = super::trace::CallTrace::start(
            self.callbacks.request_trace(&context),
            &self.handshake,
            &self.version,
            context.stage,
        );
        let streaming = stream.is_some();
        let mut result = self
            .dispatch_call(method, context, params, payload, stream, &mut trace)
            .await;
        if let Some(trace) = trace.as_mut() {
            let span = trace.finish(
                result.as_ref().map(|call| call.reply.payload.len()),
                streaming,
            );
            if let Ok(call) = &mut result {
                call.span = span;
            }
        }
        result
    }

    async fn dispatch_call(
        &self,
        method: &str,
        context: CallContext,
        params: serde_json::Value,
        payload: Bytes,
        stream: Option<StreamIngress>,
        trace: &mut Option<super::trace::CallTrace<'_>>,
    ) -> Result<CompletedCall, RpcError> {
        let timeout = self.call_timeout(method, &context)?;
        let slot = Arc::new(self.slots.clone().try_acquire_owned().map_err(|error| {
            if matches!(error, tokio::sync::TryAcquireError::Closed) {
                RpcError::Closed(None)
            } else {
                RpcError::Overloaded
            }
        })?);
        let queued_at = Instant::now();
        let execution = self.shared.execution.enter().await;
        let wait = queued_at.elapsed();
        if let Some(trace) = trace {
            trace.admitted(wait);
        }
        tracing::debug!(
            event = "plugin.rpc.admission",
            instance_id = context.instance_id,
            stage = ?context.stage,
            request_id = context.request_id,
            attempt_id = context.attempt_id,
            wait_ms = wait.as_millis() as u64,
            wait_us = wait.as_micros() as u64,
            outcome = execution.as_ref().map_or_else(|error| error.diagnostic().0, |_| "admitted"),
            "插件 RPC 执行准入完成"
        );
        let execution = execution?;
        let deadline = tokio::time::Instant::now() + timeout;
        let barrier = match &self.barrier {
            None => None,
            Some(barrier) => tokio::time::timeout_at(
                deadline,
                barrier.enter(&self.handshake, context.stage, &self.shared),
            )
            .await
            .map_err(|_| RpcError::Timeout)??,
        };
        let encoding = Instant::now();
        let payload_bytes = payload.len();
        let call = PreparedCall::new(context, &params, payload).map_err(invalid_frame)?;
        drop(params);
        let encoded = Instant::now();
        let mut bytes =
            tokio::time::timeout_at(deadline, self.data_bytes.reserve(call.maximum_bytes()))
                .await
                .map_err(|_| RpcError::Timeout)??;
        let ordered = Instant::now();
        // 先取得载荷与队列名额。仅编号、登记和同步入队需要严格的 FIFO 顺序
        let sender = tokio::time::timeout_at(deadline, self.data.reserve())
            .await
            .map_err(|_| RpcError::Timeout)?
            .map_err(|_| RpcError::Closed(None))?;
        let mut next_call = tokio::time::timeout_at(deadline, self.next_call.lock())
            .await
            .map_err(|_| RpcError::Timeout)?;
        let id = *next_call;
        *next_call = id.checked_add(2).ok_or(RpcError::Capacity)?;
        let binding = Instant::now();
        let (context, frame) = call.bind(id, method).map_err(invalid_frame)?;
        let used = frame.payload_bytes() as usize;
        if bytes.num_permits() > used {
            drop(bytes.split(bytes.num_permits() - used));
        }
        tracing::debug!(
            event = "plugin.rpc.outbound",
            stage = ?context.stage,
            payload_bytes = frame.payload_bytes(),
            encode_us = (encoded.duration_since(encoding) + binding.elapsed()).as_micros() as u64,
            budget_wait_us = ordered.duration_since(encoded).as_micros() as u64,
            order_wait_us = binding.duration_since(ordered).as_micros() as u64,
            reserved_bytes = self.data_bytes.reserved_bytes(),
            "插件调用获得写入额度"
        );
        // 立即就绪的许可不会主动检查已过期限，编码超时也不能提交一次上游调用
        if tokio::time::Instant::now() >= deadline {
            return Err(RpcError::Timeout);
        }
        let streaming = stream.is_some();
        let started = self.shared.begin_call(
            context,
            deadline,
            stream,
            super::barrier::CallAdmission {
                slot: slot.clone(),
                execution,
                barrier,
            },
            self.callbacks.clone(),
            trace.as_ref().map(|trace| trace.meter.clone()),
        )?;
        let mut guard = CallGuard {
            shared: Arc::clone(&self.shared),
            id: started.id,
            armed: true,
        };
        sender.send(QueuedCall::new(id, frame, bytes, streaming));
        drop(next_call);
        if let Some(trace) = trace {
            trace.submitted(payload_bytes);
        }
        let result = tokio::select! {
            biased;
            () = started.deadline.wait() => Err(()),
            result = started.received => Ok(result),
        };
        let reply = match result {
            Ok(Ok(result)) => {
                guard.armed = false;
                result?
            }
            Ok(Err(_)) => {
                self.shared.cancel(started.id, RpcError::Closed(None));
                guard.armed = false;
                return Err(RpcError::Closed(None));
            }
            Err(_) => {
                self.shared.cancel(started.id, RpcError::Timeout);
                guard.armed = false;
                return Err(RpcError::Timeout);
            }
        };
        Ok(CompletedCall {
            span: None,
            slot,
            id: started.id,
            deadline: started.deadline,
            reply,
        })
    }

    pub async fn call(
        &self,
        method: &str,
        context: CallContext,
        params: serde_json::Value,
        payload: impl Into<Bytes>,
    ) -> Result<RpcReply, RpcError> {
        self.send_call(method, context, params, payload.into(), None)
            .await
            .map(|completed| completed.reply)
    }

    pub(crate) async fn call_with_trace(
        &self,
        method: &str,
        context: CallContext,
        params: serde_json::Value,
        payload: Bytes,
    ) -> Result<(RpcReply, Option<super::Span>), RpcError> {
        self.send_call(method, context, params, payload, None)
            .await
            .map(|completed| (completed.reply, completed.span))
    }

    pub async fn call_stream(
        self: &Arc<Self>,
        method: &str,
        context: CallContext,
        params: serde_json::Value,
        payload: impl Into<Bytes>,
    ) -> Result<RpcStream, RpcError> {
        // 窗口只约束未消费的传输分片，独立于非流式响应的收集预算
        const WINDOW_BYTES: u32 = 256 * 1024;
        const WINDOW_FRAMES: u32 = 32;
        let (stream, receiver) =
            StreamIngress::new(WINDOW_BYTES, WINDOW_FRAMES, self.reassembly.clone());
        let completed = self
            .send_call(method, context, params, payload.into(), Some(stream))
            .await?;
        Ok(RpcStream {
            initial: completed.reply,
            trace: completed.span.map(super::trace::StreamTrace::new),
            receiver: Some(receiver),
            deadline: completed.deadline,
            id: completed.id,
            shared: Arc::clone(&self.shared),
            _slot: completed.slot,
            _session: Arc::clone(self),
        })
    }

    pub fn quiesce(&self) {
        self.shared.expect_stop();
        self.slots.close();
        self.shared.send_control(Frame::control(Message::Quiesce));
    }

    pub async fn shutdown(&self, grace: Duration) {
        let deadline = tokio::time::Instant::now() + grace;
        self.shutdown_until(deadline).await;
    }

    pub(crate) async fn shutdown_until(&self, deadline: tokio::time::Instant) {
        self.shared.expect_stop();
        self.shared.send_control(Frame::control(Message::Shutdown));
        if tokio::time::timeout_at(deadline, self.settle_shutdown())
            .await
            .is_err()
        {
            self.shared.fail(RpcError::Closed(None));
            // 强制停止没有第二段宽限；退出和回调析构是返回前必须确认的事实
            self.settle_shutdown().await;
        }
    }

    async fn settle_shutdown(&self) {
        self.shared.process.exited().await;
        // 不等待监控任务调度；先撤销父调用并中止其回调，再确认回调 future 已析构
        self.shared.fail(RpcError::Closed(None));
        self.shared.wait_for_callbacks(self.limits).await;
    }
}

impl Drop for RpcSession {
    fn drop(&mut self) {
        self.shared.expect_stop();
        self.shared.fail(RpcError::Closed(None));
    }
}

struct CallGuard {
    shared: Arc<Shared>,
    id: u64,
    armed: bool,
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if self.armed {
            self.shared.cancel(self.id, RpcError::Cancelled);
        }
    }
}

struct CompletedCall {
    span: Option<super::Span>,
    slot: Arc<OwnedSemaphorePermit>,
    id: u64,
    deadline: CallDeadline,
    reply: RpcReply,
}
