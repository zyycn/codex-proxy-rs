//! 验证插件各调用阶段的宿主回调分派

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures::future::BoxFuture;
use gateway_plugin_runtime::{CallbackHandler, RpcReply};
use gateway_plugin_sdk::{
    CallContext, PluginFault, Stage,
    call::{host::HTTP_DO, middleware::NEXT_METHOD},
};
use serde_json::json;

#[derive(Default)]
struct Callbacks {
    called: AtomicUsize,
}

impl CallbackHandler for Callbacks {
    fn call(
        &self,
        context: CallContext,
        method: String,
        _params: serde_json::Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'static, Result<RpcReply, PluginFault>> {
        self.called.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            Ok(RpcReply {
                result: json!({"stage":context.stage,"method":method}),
                payload,
            })
        })
    }
}

#[tokio::test]
async fn callbacks_preserve_the_parent_stage_and_method() {
    let callbacks = Arc::new(Callbacks::default());
    let (_cache, session) = super::session::session(Arc::clone(&callbacks)).await;
    // RPC 只区分可暂停预算的 next 和普通回调，具体能力由回调处理器分派
    let methods = [HTTP_DO, NEXT_METHOD];
    let stages = [
        Stage::Registration,
        Stage::Configuration,
        Stage::Authentication,
        Stage::Routing,
        Stage::Scheduling,
        Stage::Retry,
        Stage::Http,
        Stage::Service,
        Stage::WebSocket,
        Stage::Request,
        Stage::Attempt,
        Stage::Outbound,
        Stage::Upstream,
        Stage::Observation,
        Stage::Management,
        Stage::CommandLine,
        Stage::PublicManagement,
        Stage::Maintenance,
    ];
    for stage in stages {
        for method in methods {
            let reply = session
                .call(
                    "callback_method",
                    session.context(stage, Duration::from_secs(2)),
                    json!({"method":method}),
                    vec![],
                )
                .await
                .unwrap();
            assert_eq!(reply.result, json!({"stage":stage,"method":method}));
        }
    }
    assert_eq!(
        callbacks.called.load(Ordering::Relaxed),
        methods.len() * stages.len()
    );
    session.shutdown(Duration::from_secs(1)).await;
}
