//! 验证真实插件 RPC 会话的启动重试、并发调用、关闭与资源回收

use std::{
    error::Error as _,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use futures::future::BoxFuture;
use gateway_plugin_runtime::{
    CallbackHandler, PackageLimits, RpcError, RpcLimits, RpcReply, RpcSession, ValidatedPackage,
};
use gateway_plugin_sdk::{CallContext, ErrorCode, FrameError, Handshake, PluginFault, Stage};
use serde_json::json;
use tokio::sync::{Barrier, Notify};

const LARGE_JSON_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub(super) struct Callbacks {
    called: AtomicUsize,
    nested: Mutex<Option<Weak<RpcSession>>>,
}

struct BlockFirstCallback {
    started: Arc<Notify>,
    on_drop: Mutex<Option<CallbackDrop>>,
}

impl BlockFirstCallback {
    fn gated() -> (Arc<Self>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, dropping) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let callbacks = Arc::new(Self {
            started: Arc::new(Notify::new()),
            on_drop: Mutex::new(Some(CallbackDrop {
                entered,
                release: released,
            })),
        });
        (callbacks, dropping, release)
    }
}

#[derive(Default)]
pub(super) struct LifecycleCallbacks {
    pub(super) begun: AtomicUsize,
    pub(super) finished: AtomicUsize,
}

struct LargeReplyCallbacks;

#[derive(Default)]
struct BudgetCallbacks {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl CallbackHandler for BudgetCallbacks {
    fn call(
        &self,
        context: CallContext,
        _method: String,
        _params: serde_json::Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'static, Result<RpcReply, PluginFault>> {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            started.notify_one();
            release.notified().await;
            Ok(RpcReply {
                result: json!({"budget_ms": context.timeout_ms}),
                payload,
            })
        })
    }
}

impl CallbackHandler for LargeReplyCallbacks {
    fn call(
        &self,
        _context: CallContext,
        _method: String,
        params: serde_json::Value,
        _payload: Vec<u8>,
    ) -> BoxFuture<'static, Result<RpcReply, PluginFault>> {
        Box::pin(async move {
            if !params.is_null() {
                let mut error = PluginFault::new(ErrorCode::Upstream, "upstream failed");
                error.send_state = gateway_plugin_sdk::SendState::Sent;
                error.http_status = Some(502);
                error.details = Some(params);
                return Err(error);
            }
            Ok(RpcReply {
                result: json!({"text": "x".repeat(LARGE_JSON_BYTES)}),
                payload: Vec::new(),
            })
        })
    }
}

struct CallbackDrop {
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

#[derive(Default)]
struct GatedFirstBegin {
    entered: Notify,
    released: Mutex<bool>,
    release: Condvar,
}

impl GatedFirstBegin {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.release.notify_one();
    }
}

impl Drop for CallbackDrop {
    fn drop(&mut self) {
        // 让回调在析构中停住，区分已经发出 abort 和实际完成清理
        let _ = self.entered.send(());
        let _ = self.release.recv_timeout(Duration::from_secs(5));
    }
}

impl CallbackHandler for BlockFirstCallback {
    fn call(
        &self,
        _context: CallContext,
        _method: String,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'static, Result<RpcReply, PluginFault>> {
        let started = Arc::clone(&self.started);
        let on_drop = self.on_drop.lock().unwrap().take();
        Box::pin(async move {
            if let Some(_drop) = on_drop {
                started.notify_one();
                futures::future::pending().await
            } else {
                Ok(RpcReply {
                    result: params,
                    payload,
                })
            }
        })
    }
}

impl CallbackHandler for LifecycleCallbacks {
    fn begin(&self, _context: &CallContext, _deadline: &gateway_plugin_sdk::client::CallDeadline) {
        self.begun.fetch_add(1, Ordering::Relaxed);
    }

    fn finish(&self, _context: &CallContext) {
        self.finished.fetch_add(1, Ordering::Relaxed);
    }

    fn call(
        &self,
        _context: CallContext,
        _method: String,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'static, Result<RpcReply, PluginFault>> {
        Box::pin(async move {
            Ok(RpcReply {
                result: params,
                payload,
            })
        })
    }
}

impl CallbackHandler for GatedFirstBegin {
    fn begin(&self, context: &CallContext, _deadline: &gateway_plugin_sdk::client::CallDeadline) {
        if context.call_id == 1 {
            self.entered.notify_one();
            let released = self.released.lock().unwrap();
            drop(
                self.release
                    .wait_while(released, |released| !*released)
                    .unwrap(),
            );
        }
    }

    fn call(
        &self,
        _context: CallContext,
        _method: String,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'static, Result<RpcReply, PluginFault>> {
        Box::pin(async move {
            Ok(RpcReply {
                result: params,
                payload,
            })
        })
    }
}

impl CallbackHandler for Callbacks {
    fn call(
        &self,
        context: CallContext,
        _method: String,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'static, Result<RpcReply, PluginFault>> {
        self.called.fetch_add(1, Ordering::Relaxed);
        let nested = self.nested.lock().unwrap().as_ref().and_then(Weak::upgrade);
        Box::pin(async move {
            if let Some(nested) = nested {
                nested
                    .call("echo", context, params, payload)
                    .await
                    .map_err(|_| PluginFault::new(ErrorCode::Fault, "nested call failed"))
            } else {
                Ok(RpcReply {
                    result: params,
                    payload,
                })
            }
        })
    }
}

pub(super) async fn session<C>(callbacks: Arc<C>) -> (tempfile::TempDir, Arc<RpcSession>)
where
    C: CallbackHandler + 'static,
{
    let (cache, prepared, handshake, processes) = prepared_session();
    let session = RpcSession::start(
        prepared,
        handshake,
        RpcLimits::default(),
        &processes,
        callbacks,
    )
    .await
    .unwrap();
    (cache, Arc::new(session))
}

pub(super) fn prepared_session() -> (
    tempfile::TempDir,
    Arc<gateway_plugin_runtime::PreparedPackage>,
    Handshake,
    gateway_host::process::ProcessSupervisor,
) {
    let cache = tempfile::tempdir().unwrap();
    let package = Arc::new(
        ValidatedPackage::read(
            crate::support::package(crate::support::worker()),
            None,
            PackageLimits::default(),
        )
        .unwrap(),
    );
    let prepared = Arc::new(package.prepare(cache.path()).unwrap());
    let handshake = Handshake {
        protocol_version: gateway_plugin_sdk::PROTOCOL_VERSION,
        artifact_sha256: package.digest().into(),
        plugin_id: package.manifest().plugin_id().unwrap(),
        instance_id: "test-instance".into(),
        generation: 1,
        incarnation: uuid::Uuid::new_v4().to_string(),
        configuration: json!({}),
        contributes: gateway_plugin_sdk::Contributions::new(),
    };
    let processes =
        gateway_host::process::ProcessSupervisor::new(std::num::NonZeroUsize::new(128).unwrap());
    (cache, prepared, handshake, processes)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn newly_unpacked_busy_executable_recovers_within_startup_deadline() {
    let (_cache, prepared, handshake, processes) = prepared_session();
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .open(prepared.executable())
        .unwrap();
    let closing = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(writer);
    });
    let session = RpcSession::start(
        prepared,
        handshake,
        RpcLimits::default(),
        &processes,
        Arc::new(Callbacks::default()),
    )
    .await
    .unwrap();
    closing.await.unwrap();
    session.shutdown(Duration::from_secs(1)).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn persistently_busy_executable_stops_retrying_and_releases_capacity() {
    let (_cache, prepared, handshake, _) = prepared_session();
    let processes =
        gateway_host::process::ProcessSupervisor::new(std::num::NonZeroUsize::new(1).unwrap());
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .open(prepared.executable())
        .unwrap();
    let limits = RpcLimits {
        handshake_timeout: Duration::from_millis(100),
        ..RpcLimits::default()
    };
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        RpcSession::start(
            Arc::clone(&prepared),
            handshake.clone(),
            limits,
            &processes,
            Arc::new(Callbacks::default()),
        ),
    )
    .await
    .expect("bounded startup");
    assert!(matches!(
        result,
        Err(RpcError::Start(
            gateway_host::process::ProcessStartError::Spawn {
                kind: std::io::ErrorKind::ExecutableFileBusy,
                ..
            }
        ))
    ));
    drop(writer);
    let session = RpcSession::start(
        prepared,
        handshake,
        RpcLimits::default(),
        &processes,
        Arc::new(Callbacks::default()),
    )
    .await
    .unwrap();
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_returns_after_in_flight_callback_future_is_dropped() {
    let (callbacks, dropping, release) = BlockFirstCallback::gated();
    let (_cache, session) = session(Arc::clone(&callbacks)).await;
    let callback_started = callbacks.started.notified();
    let calling = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            session
                .call(
                    "callback",
                    session.context(Stage::Management, Duration::from_secs(30)),
                    json!({}),
                    vec![],
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), callback_started)
        .await
        .expect("callback started");

    session.quiesce();
    let (settled, completion) = mpsc::channel();
    let closing = tokio::spawn(async move {
        session.shutdown(Duration::from_secs(1)).await;
        settled.send(()).unwrap();
    });
    dropping.recv_timeout(Duration::from_secs(5)).unwrap();
    // 析构占用调度线程，屏障和早退检查不依赖同一个 runtime 的计时器
    let early = completion.recv_timeout(Duration::from_millis(100));
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), closing)
        .await
        .expect("session shutdown")
        .unwrap();
    assert!(matches!(early, Err(mpsc::RecvTimeoutError::Timeout)));
    assert!(matches!(calling.await.unwrap(), Err(RpcError::Closed(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_call_keeps_callback_capacity_until_cleanup_finishes() {
    let (callbacks, dropping, release) = BlockFirstCallback::gated();
    let (_cache, prepared, handshake, processes) = prepared_session();
    let session = RpcSession::start(
        prepared,
        handshake,
        RpcLimits {
            maximum_callbacks: 1,
            ..RpcLimits::default()
        },
        &processes,
        callbacks.clone(),
    )
    .await
    .unwrap();
    let callback = || {
        session.call(
            "callback",
            session.context(Stage::Management, Duration::from_secs(2)),
            json!({}),
            vec![],
        )
    };
    let mut first = Box::pin(callback());
    tokio::select! {
        () = callbacks.started.notified() => {}
        _ = &mut first => panic!("expected pending callback"),
    }
    drop(first);
    dropping.recv_timeout(Duration::from_secs(5)).unwrap();
    let blocked = callback().await;
    release.send(()).unwrap();
    assert!(matches!(
        blocked,
        Err(RpcError::Remote(PluginFault {
            code: ErrorCode::Capacity,
            ..
        }))
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match callback().await {
                Ok(_) => break,
                Err(RpcError::Remote(fault)) if fault.code == ErrorCode::Capacity => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("unexpected callback error: {error}"),
            }
        }
    })
    .await
    .expect("callback capacity released after cleanup");
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn real_process_round_trips_raw_bytes_and_reentrant_callbacks() {
    let callbacks = Arc::new(Callbacks::default());
    let (_cache, session) = session(Arc::clone(&callbacks)).await;
    assert_eq!(
        session
            .context(Stage::Registration, Duration::MAX)
            .timeout_ms,
        5_000
    );
    *callbacks.nested.lock().unwrap() = Some(Arc::downgrade(&session));
    let context = session.context(Stage::Management, Duration::from_secs(2));
    let reply = session
        .call(
            "callback",
            context,
            json!({"hello": "世界"}),
            vec![0, 255, 128],
        )
        .await
        .unwrap();
    assert_eq!(reply.result, json!({"hello": "世界"}));
    assert_eq!(reply.payload, [0, 255, 128]);
    assert_eq!(callbacks.called.load(Ordering::Relaxed), 1);
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn declared_stage_budget_covers_long_callback_without_affecting_other_calls() {
    let (_cache, prepared, mut handshake, processes) = prepared_session();
    handshake.configuration = json!({"call_budgets_ms":{"maintenance":600_000,"management":40}});
    let callbacks = Arc::new(BudgetCallbacks::default());
    let session = Arc::new(
        RpcSession::start(
            prepared,
            handshake,
            RpcLimits::default(),
            &processes,
            callbacks.clone(),
        )
        .await
        .unwrap(),
    );
    let calling = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            session
                .call(
                    "callback",
                    session.context(Stage::Maintenance, session.budget(Stage::Maintenance)),
                    json!({}),
                    vec![],
                )
                .await
        })
    };
    callbacks.started.notified().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(125)).await;
    assert!(!calling.is_finished());
    tokio::time::resume();
    let short = session
        .call(
            "hang",
            session.context(Stage::Management, session.budget(Stage::Management)),
            json!({}),
            vec![],
        )
        .await;
    assert!(matches!(short, Err(RpcError::Timeout)));
    callbacks.release.notify_one();
    let reply = calling.await.unwrap().unwrap();
    assert_eq!(reply.result, json!({"budget_ms":600_000}));
    assert!(session.is_ready());
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn invalid_budget_rejects_candidate_before_business_and_releases_process_capacity() {
    let (_cache, prepared, mut handshake, _) = prepared_session();
    let processes =
        gateway_host::process::ProcessSupervisor::new(std::num::NonZeroUsize::new(1).unwrap());
    handshake.configuration = json!({"call_budgets_ms":{"maintenance":0}});
    let callbacks = Arc::new(LifecycleCallbacks::default());
    let result = RpcSession::start(
        prepared.clone(),
        handshake.clone(),
        RpcLimits::default(),
        &processes,
        callbacks.clone(),
    )
    .await;
    assert!(matches!(
        result,
        Err(RpcError::Budget(
            gateway_plugin_sdk::CallBudgetError::Invalid {
                stage: Stage::Maintenance,
                milliseconds: 0,
            }
        ))
    ));
    assert_eq!(callbacks.begun.load(Ordering::Relaxed), 0);
    handshake.configuration = json!({});
    handshake.incarnation = uuid::Uuid::new_v4().to_string();
    let session = RpcSession::start(
        prepared,
        handshake,
        RpcLimits::default(),
        &processes,
        callbacks,
    )
    .await
    .unwrap();
    assert!(
        session
            .call(
                "echo",
                session.context(Stage::Maintenance, session.budget(Stage::Maintenance)),
                json!({}),
                vec![]
            )
            .await
            .is_ok()
    );
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn slow_management_call_does_not_block_an_independent_call() {
    let (_cache, session) = session(Arc::new(Callbacks::default())).await;
    let context = session.context(Stage::Management, Duration::from_secs(2));
    let slow_session = Arc::clone(&session);
    let slow =
        tokio::spawn(async move { slow_session.call("slow", context, json!({}), vec![]).await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let fast = session.call(
        "echo",
        session.context(Stage::Request, Duration::from_millis(250)),
        json!({}),
        vec![],
    );
    assert!(fast.await.is_ok());
    assert!(!slow.is_finished());
    assert!(slow.await.unwrap().is_ok());
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn large_json_and_binary_payload_round_trip_through_calls_and_callbacks() {
    let callbacks = Arc::new(Callbacks::default());
    let (_cache, session) = session(Arc::clone(&callbacks)).await;
    let payload = (0..4 * 1024 * 1024 + 17)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let params = json!({"large": "x".repeat(256 * 1024)});
    for method in ["echo", "callback"] {
        let reply = session
            .call(
                method,
                session.context(Stage::Request, Duration::from_secs(30)),
                params.clone(),
                payload.clone(),
            )
            .await
            .unwrap();
        assert_eq!(reply.result, params);
        assert_eq!(reply.payload, payload);
    }
    assert_eq!(callbacks.called.load(Ordering::Relaxed), 1);
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn invalid_method_does_not_close_the_session_or_begin_callbacks() {
    let callbacks = Arc::new(LifecycleCallbacks::default());
    let (_cache, session) = session(Arc::clone(&callbacks)).await;
    let method = "x".repeat(129);
    let error = session
        .call(
            &method,
            session.context(Stage::Request, Duration::from_secs(2)),
            json!({}),
            vec![],
        )
        .await
        .err()
        .expect("invalid method must fail");
    assert!(matches!(error, RpcError::Context(_)));
    assert!(matches!(
        session
            .call_stream(
                &method,
                session.context(Stage::Request, Duration::from_secs(2)),
                json!({}),
                vec![],
            )
            .await,
        Err(RpcError::Context(_))
    ));
    assert_eq!(callbacks.begun.load(Ordering::Relaxed), 0);
    assert!(session.is_ready());
    let reply = session
        .call(
            "echo",
            session.context(Stage::Request, Duration::from_secs(2)),
            json!({"still": "ready"}),
            vec![1, 2, 3],
        )
        .await
        .unwrap();
    assert_eq!(reply.result, json!({"still": "ready"}));
    assert_eq!(reply.payload, [1, 2, 3]);
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn large_callback_results_and_errors_preserve_details_and_send_state() {
    let (_cache, session) = session(Arc::new(LargeReplyCallbacks)).await;
    let callback = |error_details| {
        session.call(
            "callback",
            session.context(Stage::Request, Duration::from_secs(2)),
            error_details,
            vec![],
        )
    };
    let reply = callback(json!(null)).await.unwrap();
    assert_eq!(reply.result, json!({"text": "x".repeat(LARGE_JSON_BYTES)}));

    let details = json!({"provider": {"raw_upstream_error": "x".repeat(LARGE_JSON_BYTES)}});
    for streaming in [false, true] {
        let result = if streaming {
            session
                .call_stream(
                    "callback",
                    session.context(Stage::Request, Duration::from_secs(2)),
                    details.clone(),
                    vec![],
                )
                .await
                .map(drop)
        } else {
            callback(details.clone()).await.map(drop)
        };
        assert!(matches!(
            result,
            Err(RpcError::Remote(PluginFault {
                code: ErrorCode::Upstream,
                send_state: gateway_plugin_sdk::SendState::Sent,
                http_status: Some(502),
                details: Some(received),
                ..
            })) if received == details
        ));
    }
    assert!(session.is_ready());
    let reply = session
        .call(
            "echo",
            session.context(Stage::Request, Duration::from_secs(2)),
            json!({"still": "ready"}),
            vec![1, 2, 3],
        )
        .await
        .unwrap();
    assert_eq!(reply.payload, [1, 2, 3]);
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_calls_keep_their_wire_ids_monotonic() {
    let callbacks = Arc::new(GatedFirstBegin::default());
    let entered = callbacks.entered.notified();
    let (_cache, session) = session(Arc::clone(&callbacks)).await;
    let ready = Arc::new(Barrier::new(17));
    let mut calls = Vec::with_capacity(16);
    for index in 0..16 {
        let session = Arc::clone(&session);
        let ready = Arc::clone(&ready);
        calls.push(tokio::spawn(async move {
            ready.wait().await;
            if index % 2 == 0 {
                session
                    .call(
                        "echo",
                        session.context(Stage::Request, Duration::from_secs(5)),
                        json!({"index": index}),
                        vec![],
                    )
                    .await?;
            } else {
                let mut stream = session
                    .call_stream(
                        "stream",
                        session.context(Stage::Request, Duration::from_secs(5)),
                        json!({"index": index}),
                        vec![],
                    )
                    .await?;
                while stream.next().await?.is_some() {}
            }
            Ok::<(), RpcError>(())
        }));
    }
    ready.wait().await;
    entered.await;
    // 暂停首个 begin，给其他并发调用留出竞争发送顺序的时间
    tokio::time::sleep(Duration::from_millis(20)).await;
    callbacks.release();
    for call in calls {
        call.await.unwrap().unwrap();
    }
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_call_waiting_for_send_order_does_not_block_following_calls() {
    let callbacks = Arc::new(GatedFirstBegin::default());
    let entered = callbacks.entered.notified();
    let (_cache, session) = session(Arc::clone(&callbacks)).await;
    let first = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            session
                .call(
                    "echo",
                    session.context(Stage::Request, Duration::from_secs(2)),
                    json!("first"),
                    vec![],
                )
                .await
        })
    };
    entered.await;

    let queued = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            session
                .call(
                    "echo",
                    session.context(Stage::Request, Duration::from_secs(2)),
                    json!("cancelled"),
                    vec![],
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    queued.abort();
    assert!(matches!(queued.await, Err(error) if error.is_cancelled()));

    let following = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            session
                .call(
                    "echo",
                    session.context(Stage::Request, Duration::from_secs(2)),
                    json!("following"),
                    vec![],
                )
                .await
        })
    };
    callbacks.release();
    assert_eq!(first.await.unwrap().unwrap().result, json!("first"));
    assert_eq!(following.await.unwrap().unwrap().result, json!("following"));
    assert!(session.is_ready());
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiting_for_send_order_consumes_the_original_call_deadline() {
    let callbacks = Arc::new(GatedFirstBegin::default());
    let entered = callbacks.entered.notified();
    let (_cache, session) = session(Arc::clone(&callbacks)).await;
    let first = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            session
                .call(
                    "echo",
                    session.context(Stage::Request, Duration::from_secs(2)),
                    json!("first"),
                    vec![],
                )
                .await
        })
    };
    entered.await;

    let waiting = session
        .call(
            "echo",
            session.context(Stage::Request, Duration::from_millis(30)),
            json!("expired"),
            vec![],
        )
        .await;
    assert!(matches!(waiting, Err(RpcError::Timeout)));

    callbacks.release();
    assert!(first.await.unwrap().is_ok());
    assert!(
        session
            .call(
                "echo",
                session.context(Stage::Request, Duration::from_secs(1)),
                json!("following"),
                vec![],
            )
            .await
            .is_ok()
    );
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn unknown_parent_cannot_borrow_another_calls_resources() {
    let callbacks = Arc::new(Callbacks::default());
    let (_cache, session) = session(Arc::clone(&callbacks)).await;
    let reply = session
        .call(
            "forged_callback",
            session.context(Stage::Management, Duration::from_secs(2)),
            json!({}),
            vec![],
        )
        .await;
    assert!(matches!(reply, Err(RpcError::Protocol(_))));
    assert_eq!(callbacks.called.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn explicit_policy_denial_keeps_its_error_kind_and_status() {
    let (_cache, session) = session(Arc::new(Callbacks::default())).await;
    let reply = session
        .call(
            "deny",
            session.context(Stage::Request, Duration::from_secs(2)),
            json!({}),
            vec![],
        )
        .await;
    assert!(matches!(
        reply,
        Err(RpcError::Remote(PluginFault {
            code: ErrorCode::Rejected,
            http_status: Some(403),
            ..
        }))
    ));
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn queued_cancellation_survives_backpressure_but_a_stalled_writer_is_bounded() {
    for recover in [true, false] {
        let (cache, prepared, handshake, processes) = prepared_session();
        let session = RpcSession::start(
            prepared,
            handshake,
            RpcLimits {
                maximum_queue_timeout: Duration::from_secs(2),
                ..Default::default()
            },
            &processes,
            Arc::new(Callbacks::default()),
        )
        .await
        .unwrap();
        let entered = cache.path().join("frame-entered");
        let release = cache.path().join("frame-release");
        let mut hanging = Box::pin(session.call(
            "hang",
            session.context(Stage::Request, Duration::from_secs(10)),
            json!({}),
            vec![],
        ));
        assert!(futures::poll!(&mut hanging).is_pending());
        session
            .call(
                "pause_next_frame",
                session.context(Stage::Request, Duration::from_secs(10)),
                json!({"entered": entered, "release": release}),
                vec![],
            )
            .await
            .unwrap();
        let mut blocked = Box::pin(session.call(
            "echo",
            session.context(Stage::Request, Duration::from_secs(10)),
            json!({}),
            vec![42; 4 * 1024 * 1024],
        ));
        assert!(futures::poll!(&mut blocked).is_pending());
        tokio::time::timeout(Duration::from_secs(5), async {
            while !entered.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        drop(hanging);
        // Cancel 尚未写出，不能将共享写泵的排队时间视为对端拒绝确认
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert!(session.is_ready(), "queued cancellation closed the session");
        if recover {
            std::fs::write(release, b"ready").unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(5), blocked)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(reply.payload, vec![42; 4 * 1024 * 1024]);
            assert!(
                session
                    .call(
                        "echo",
                        session.context(Stage::Request, Duration::from_secs(2)),
                        json!("after-cancel"),
                        vec![],
                    )
                    .await
                    .is_ok()
            );
        } else {
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(3), blocked)
                    .await
                    .unwrap(),
                Err(RpcError::Cancelled)
            ));
            assert!(!session.is_ready());
        }
        session.shutdown(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn cancellation_confirmation_survives_peer_backpressure() {
    let (cache, session) = session(Arc::new(Callbacks::default())).await;
    let entered = cache.path().join("cancel-entered");
    let release = cache.path().join("cancel-release");
    let mut hanging = Box::pin(session.call(
        "hang",
        session.context(Stage::Request, Duration::from_secs(10)),
        json!({}),
        vec![],
    ));
    assert!(futures::poll!(&mut hanging).is_pending());
    session
        .call(
            "pause_next_frame",
            session.context(Stage::Request, Duration::from_secs(10)),
            json!({"entered": entered, "release": release}),
            vec![],
        )
        .await
        .unwrap();
    drop(hanging);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !entered.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // 小控制帧已写入管道，但对端仍可能在处理此前排队的调用与确认
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(
        session.is_ready(),
        "pending confirmation closed the session"
    );
    std::fs::write(release, b"ready").unwrap();
    let reply = session
        .call(
            "echo",
            session.context(Stage::Request, Duration::from_secs(2)),
            json!("after-cancel"),
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(reply.result, json!("after-cancel"));
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn ignored_cancellation_closes_the_incarnation_and_settles_other_calls() {
    let (_cache, prepared, handshake, processes) = prepared_session();
    let session = RpcSession::start(
        prepared,
        handshake,
        RpcLimits {
            maximum_queue_timeout: Duration::from_millis(350),
            ..Default::default()
        },
        &processes,
        Arc::new(Callbacks::default()),
    )
    .await
    .unwrap();
    let first = session.call(
        "hang_uncancellable",
        session.context(Stage::Request, Duration::from_millis(100)),
        json!({}),
        vec![],
    );
    let second = session.call(
        "hang",
        session.context(Stage::Request, Duration::from_secs(10)),
        json!({}),
        vec![],
    );
    let (first, second) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(first, second)
    })
    .await
    .expect("unacknowledged cancellation must close the session before other calls expire");
    assert!(matches!(first, Err(RpcError::Timeout)));
    assert!(matches!(second, Err(RpcError::Timeout)));
    assert!(!session.is_ready());
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn child_crash_fails_the_call_without_waiting_for_its_deadline() {
    let (_cache, session) = session(Arc::new(Callbacks::default())).await;
    let call = session.call(
        "crash",
        session.context(Stage::Request, Duration::from_secs(30)),
        json!({}),
        vec![],
    );
    let result = tokio::time::timeout(Duration::from_secs(2), call)
        .await
        .unwrap();
    assert!(matches!(result, Err(RpcError::Closed(_))));
}

#[tokio::test]
async fn malformed_worker_frames_fail_boundedly_and_release_call_resources() {
    for method in [
        "malformed_empty_stream",
        "malformed_truncated_frame",
        "malformed_frame_length",
        "malformed_metadata",
    ] {
        let callbacks = Arc::new(LifecycleCallbacks::default());
        let (_cache, session) = session(Arc::clone(&callbacks)).await;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            session.call(
                method,
                session.context(Stage::Request, Duration::from_secs(30)),
                json!({}),
                vec![],
            ),
        )
        .await
        .expect("malformed worker output must fail within the process boundary");
        let error = result.err().expect("malformed frame failure");
        assert!(matches!(error, RpcError::Closed(Some(_))));
        let frame = error
            .source()
            .unwrap()
            .downcast_ref::<FrameError>()
            .unwrap();
        if method == "malformed_frame_length" {
            assert!(matches!(
                frame,
                FrameError::TooLarge {
                    section: "frame header",
                    actual: 65_537,
                    maximum: 65_536
                }
            ));
        } else if method == "malformed_empty_stream" {
            assert!(matches!(frame, FrameError::Length));
        } else if method == "malformed_truncated_frame" {
            assert!(matches!(frame, FrameError::Io(_)));
        } else {
            assert!(frame.source().unwrap().is::<serde_json::Error>());
            let provider = gateway_core::error::ProviderError::new(
                gateway_core::error::ProviderErrorKind::Protocol,
                gateway_core::upstream::UpstreamSendState::Ambiguous,
            )
            .with_source(error);
            assert!(
                provider
                    .error_details()
                    .unwrap()
                    .contains("PRIVATE_INVALID_FRAME_KIND")
            );
            assert!(!format!("{provider:?} {provider}").contains("PRIVATE_INVALID_FRAME_KIND"));
        }
        assert!(!session.is_ready());
        assert_eq!(callbacks.begun.load(Ordering::Relaxed), 1);
        assert_eq!(callbacks.finished.load(Ordering::Relaxed), 1);
        session.shutdown(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn slow_stream_consumer_backpressures_the_child_without_blocking_control_calls() {
    let (_cache, prepared, handshake, processes) = prepared_session();
    // 控制队列小于一个完整的 32 帧窗口，一次读完积压分片时需合并信用
    let session = Arc::new(
        RpcSession::start(
            prepared,
            handshake,
            RpcLimits {
                maximum_calls: 2,
                maximum_callbacks: 1,
                // 夹具每次发送 8 KiB，非流式收集预算不应再缩小信用窗口
                maximum_buffered_body_bytes: 1024,
                ..RpcLimits::default()
            },
            &processes,
            Arc::new(Callbacks::default()),
        )
        .await
        .unwrap(),
    );
    let mut stream = session
        .call_stream(
            "stream",
            session.context(Stage::Request, Duration::from_secs(5)),
            json!({}),
            vec![],
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // 消费者停止读取时对端会耗尽窗口；另一个请求仍能通过独立读写循环完成
    let echo = session
        .call(
            "echo",
            session.context(Stage::Management, Duration::from_millis(500)),
            json!("ready"),
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(echo.result, json!("ready"));
    let mut count = 0;
    while let Some(chunk) = stream.next().await.unwrap() {
        assert_eq!(chunk, vec![count as u8; 8192]);
        count += 1;
    }
    assert_eq!(count, 128);
    assert!(stream.next().await.unwrap().is_none());
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn call_chunks_keep_the_original_wire_format_when_disabled_or_unsupported() {
    for (sdk, offered) in [(false, 64 * 1024), (true, 0)] {
        let (_cache, prepared, mut handshake, processes) = prepared_session();
        handshake.configuration = json!({"sdk_session": sdk});
        let session = RpcSession::start(
            prepared,
            handshake,
            RpcLimits {
                call_chunk_bytes: offered,
                ..Default::default()
            },
            &processes,
            Arc::new(Callbacks::default()),
        )
        .await
        .unwrap();
        assert_eq!(session.call_chunk_bytes(), 0);
        let body = vec![0xfb; 256 * 1024 + 1];
        let reply = session
            .call(
                "echo",
                session.context(Stage::Request, Duration::from_secs(5)),
                json!("whole"),
                body.clone(),
            )
            .await
            .unwrap();
        assert_eq!(reply.result, "whole");
        assert!(reply.payload == body);
        session.shutdown(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn call_chunks_allow_short_calls_to_finish_before_a_large_body_and_cancel_without_delivery() {
    for cancel in [false, true] {
        let (cache, prepared, mut handshake, processes) = prepared_session();
        handshake.configuration = json!({"sdk_session":true, "call_gate":cache.path()});
        let session = Arc::new(
            RpcSession::start(
                prepared,
                handshake,
                RpcLimits {
                    maximum_calls: 2,
                    // 正文比总预算多 1 字节，必须保留短调用的独立额度
                    maximum_queued_payload_bytes: 4 * 1024 * 1024,
                    ..Default::default()
                },
                &processes,
                Arc::new(Callbacks::default()),
            )
            .await
            .unwrap(),
        );
        let chunk = session.call_chunk_bytes();
        assert_eq!(chunk, 128 * 1024);
        let context = || session.context(Stage::Request, Duration::from_secs(10));
        let calls = || std::fs::read_to_string(cache.path().join("calls")).unwrap();
        let resume =
            |name| std::fs::write(cache.path().join(format!("resume-{name}")), []).unwrap();
        let paused = |name| {
            let marker = cache.path().join(name);
            tokio::time::timeout(Duration::from_secs(5), async move {
                while !marker.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
        };

        // 让首个 Call 确实进入管道再插入小请求，避免仅证明调度先后
        let body = (0..4 * 1024 * 1024 + 1)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        let mut large = Box::pin(session.call("echo", context(), json!("large"), body.clone()));
        assert!(futures::poll!(&mut large).is_pending());
        paused("start").await.unwrap();
        let mut small = Box::pin(session.call("echo", context(), json!("small"), vec![0, 255]));
        assert!(futures::poll!(&mut small).is_pending());
        resume("start");
        paused("middle").await.unwrap();

        // 输入总量仍不足大正文，小调用已被处理，大调用不能提前交付
        let reply = small.await.unwrap();
        assert_eq!(reply.result, "small");
        assert_eq!(reply.payload, [0, 255]);
        assert_eq!(calls(), "3\n");
        let probe = if cancel {
            drop(large);
            resume("middle");
            // 保持尾段阻塞，Cancel 必须截断剩余分片，后续请求仍可完整重组
            let probe = session
                .call_stream("stream_events", context(), json!({}), vec![42; chunk + 1])
                .await
                .unwrap();
            assert!(!cache.path().join("tail").exists());
            assert_eq!(calls(), "3\n5\n");
            resume("tail");
            Some(probe)
        } else {
            resume("tail");
            resume("middle");
            let reply = large.await.unwrap();
            assert_eq!(reply.result, "large");
            assert!(reply.payload == body);
            assert_eq!(calls(), "3\n1\n");
            None
        };

        // 探针流持有一个在途名额，两份大正文也不能同时占用待写预算
        // 此时仍能完成大调用，证明取消确认和写入额度都已归还
        let reply = session
            .call("echo", context(), json!("reuse"), body.clone())
            .await
            .unwrap();
        assert_eq!(reply.result, "reuse");
        assert!(reply.payload == body);
        if let Some(mut probe) = probe {
            assert!(probe.next().await.unwrap().unwrap() == vec![42; chunk + 1]);
            assert_eq!(probe.next().await.unwrap().unwrap(), b"tail");
            assert!(probe.next().await.unwrap().is_none());
        }
        assert_eq!(calls(), if cancel { "3\n5\n7\n" } else { "3\n1\n5\n" });
        assert!(session.is_ready());
        session.shutdown(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn sdk_stream_reassembles_a_maximum_event_across_multiple_windows() {
    let (_cache, prepared, mut handshake, processes) = prepared_session();
    handshake.configuration = json!({"sdk_session": true});
    let session = Arc::new(
        RpcSession::start(
            prepared,
            handshake,
            RpcLimits {
                maximum_buffered_body_bytes: 1024,
                ..RpcLimits::default()
            },
            &processes,
            Arc::new(Callbacks::default()),
        )
        .await
        .unwrap(),
    );
    let event: Vec<_> = (0..gateway_plugin_sdk::MAX_STREAM_EVENT_BYTES)
        .map(|offset| (offset % 251) as u8)
        .collect();
    let mut stream = session
        .call_stream(
            "stream_events",
            session.context(Stage::Request, Duration::from_secs(10)),
            json!({}),
            event.clone(),
        )
        .await
        .unwrap();
    assert!(stream.next().await.unwrap().unwrap() == event);
    assert_eq!(stream.next().await.unwrap().unwrap(), b"tail");
    assert!(stream.next().await.unwrap().is_none());
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn fragmented_event_can_use_a_non_power_of_two_reassembly_budget() {
    let (_cache, prepared, mut handshake, processes) = prepared_session();
    handshake.configuration = json!({"sdk_session": true});
    // 第三片仍有后续，常规翻倍扩容会越过预算
    const LIMIT: usize = 3 * 256 * 1024 + 1;
    let session = Arc::new(
        RpcSession::start(
            prepared,
            handshake,
            RpcLimits {
                maximum_reassembly_bytes: LIMIT,
                ..RpcLimits::default()
            },
            &processes,
            Arc::new(Callbacks::default()),
        )
        .await
        .unwrap(),
    );
    for size in [LIMIT + 1, LIMIT] {
        let event = vec![17; size];
        let mut stream = session
            .call_stream(
                "stream_events",
                session.context(Stage::Request, Duration::from_secs(5)),
                json!({}),
                event.clone(),
            )
            .await
            .unwrap();
        if size > LIMIT {
            assert!(matches!(stream.next().await, Err(RpcError::Overloaded)));
        } else {
            assert!(stream.next().await.unwrap().unwrap() == event);
            assert_eq!(stream.next().await.unwrap().unwrap(), b"tail");
        }
        assert!(stream.next().await.unwrap().is_none());
        assert!(session.is_ready());
    }
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn dropping_next_after_credit_is_returned_preserves_the_partial_event() {
    let callbacks = Arc::new(BudgetCallbacks::default());
    let (_cache, prepared, handshake, processes) = prepared_session();
    let session = Arc::new(
        RpcSession::start(
            prepared,
            handshake,
            RpcLimits {
                maximum_reassembly_bytes: 256 * 1024 + 1,
                maximum_queued_payload_bytes: 64,
                ..RpcLimits::default()
            },
            &processes,
            callbacks.clone(),
        )
        .await
        .unwrap(),
    );
    let mut stream = session
        .call_stream(
            "stream_partial_resume",
            session.context(Stage::Request, Duration::from_secs(5)),
            json!({}),
            vec![],
        )
        .await
        .unwrap();
    tokio::select! {
        () = callbacks.started.notified() => {}
        _ = stream.next() => panic!("the first fragment is not a complete event"),
    }
    // 保留首个调用的半个事件，额外的重组无法借用同一份额度
    let start = || {
        session.call_stream(
            "stream_partial_error",
            session.context(Stage::Request, Duration::from_secs(5)),
            json!({}),
            vec![],
        )
    };
    let mut competing = start().await.unwrap();
    assert!(matches!(competing.next().await, Err(RpcError::Overloaded)));
    assert!(competing.next().await.unwrap().is_none());
    callbacks.release.notify_one();
    let event = stream.next().await.unwrap().unwrap();
    assert_eq!(event.len(), 256 * 1024 + 1);
    assert!(event[..256 * 1024].iter().all(|&byte| byte == b'x'));
    assert_eq!(event.last(), Some(&b'y'));
    assert!(stream.next().await.unwrap().is_none());
    // 完整事件交付后立即释放重组额度，不依赖事件或流的析构
    let mut followup = start().await.unwrap();
    assert!(matches!(
        followup.next().await,
        Err(RpcError::Remote(PluginFault {
            code: ErrorCode::Timeout,
            ..
        }))
    ));
    assert!(session.is_ready());
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn terminal_fault_discards_an_unfinished_event_and_preserves_the_session() {
    let (_cache, session) = session(Arc::new(Callbacks::default())).await;
    let mut stream = session
        .call_stream(
            "stream_partial_error",
            session.context(Stage::Request, Duration::from_secs(5)),
            json!({}),
            vec![],
        )
        .await
        .unwrap();
    assert!(matches!(
        stream.next().await,
        Err(RpcError::Remote(PluginFault {
            code: ErrorCode::Timeout,
            ..
        }))
    ));
    assert!(stream.next().await.unwrap().is_none());
    assert!(session.is_ready());
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn stream_window_sequence_and_event_violations_fail_closed() {
    for method in [
        "stream_overflow",
        "stream_sequence",
        "stream_partial_end",
        "stream_event_overflow",
    ] {
        let (_cache, session) = session(Arc::new(Callbacks::default())).await;
        let mut stream = session
            .call_stream(
                method,
                session.context(Stage::Request, Duration::from_secs(5)),
                json!({}),
                vec![],
            )
            .await
            .unwrap();
        assert!(matches!(stream.next().await, Err(RpcError::Protocol(_))));
        session.shutdown(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn dropping_a_backpressured_stream_cancels_only_that_call() {
    let (_cache, session) = session(Arc::new(Callbacks::default())).await;
    let stream = session
        .call_stream(
            "stream",
            session.context(Stage::Request, Duration::from_secs(5)),
            json!({}),
            vec![],
        )
        .await
        .unwrap();
    drop(stream);
    let reply = session
        .call(
            "echo",
            session.context(Stage::Request, Duration::from_secs(1)),
            json!({}),
            vec![],
        )
        .await;
    assert!(reply.is_ok());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(session.is_ready());
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn acknowledged_timeout_does_not_interrupt_another_call() {
    let (_cache, session) = session(Arc::new(Callbacks::default())).await;
    let first = session.call(
        "hang",
        session.context(Stage::Management, Duration::from_millis(100)),
        json!({}),
        vec![],
    );
    let second = session.call(
        "slow",
        session.context(Stage::Management, Duration::from_secs(2)),
        json!("survived"),
        vec![],
    );
    let (first, second) = tokio::join!(first, second);
    assert!(matches!(first, Err(RpcError::Timeout)));
    assert_eq!(second.unwrap().result, json!("survived"));
    assert!(session.is_ready());
    session.shutdown(Duration::from_secs(1)).await;
}

struct SlowNextCallbacks;

impl CallbackHandler for SlowNextCallbacks {
    fn call(
        &self,
        _context: CallContext,
        method: String,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'static, Result<RpcReply, PluginFault>> {
        Box::pin(async move {
            assert_eq!(method, gateway_plugin_sdk::call::middleware::NEXT_METHOD);
            tokio::time::sleep(Duration::from_millis(600)).await;
            Ok(RpcReply {
                result: params,
                payload,
            })
        })
    }
}

#[tokio::test]
async fn managed_next_suspends_only_its_parent_and_not_a_concurrent_call() {
    let (_cache, session) = session(Arc::new(SlowNextCallbacks)).await;
    let delegated = session.call(
        "callback_method",
        session.context(Stage::Request, Duration::from_millis(200)),
        json!({"method": gateway_plugin_sdk::call::middleware::NEXT_METHOD}),
        Vec::new(),
    );
    let hanging = session.call(
        "hang",
        session.context(Stage::Request, Duration::from_millis(100)),
        json!({}),
        Vec::new(),
    );
    let (delegated, hanging) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(delegated, hanging)
    })
    .await
    .unwrap();
    assert!(
        delegated.is_ok(),
        "host waiting for next must outlive its processing budget"
    );
    assert!(matches!(hanging, Err(RpcError::Timeout)));
    assert!(session.is_ready());
    session.shutdown(Duration::from_secs(1)).await;
}
