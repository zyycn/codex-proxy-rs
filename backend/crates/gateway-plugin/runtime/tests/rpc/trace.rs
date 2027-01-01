//! 验证真实 RPC 的首结果、回调等待、取消与消费终态各自只写入一次

use std::{sync::Arc, time::Duration};

use futures::future::BoxFuture;
use gateway_core::diagnostics::TraceContext;
use gateway_plugin_runtime::{CallbackHandler, RpcError, RpcLimits, RpcReply, RpcSession};
use gateway_plugin_sdk::{CallContext, PluginFault, Stage, call::middleware::NEXT_METHOD};
use serde_json::json;

use super::session::prepared_session;

struct Traced(TraceContext);

impl CallbackHandler for Traced {
    fn request_trace(&self, _: &CallContext) -> TraceContext {
        self.0.attempt(2)
    }

    fn call(
        &self,
        _: CallContext,
        _: String,
        _: serde_json::Value,
        _: Vec<u8>,
    ) -> BoxFuture<'_, Result<RpcReply, PluginFault>> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(2)).await;
            Ok(RpcReply {
                result: json!({}),
                payload: vec![],
            })
        })
    }
}

async fn session(trace: &TraceContext) -> (tempfile::TempDir, Arc<RpcSession>) {
    let (cache, package, handshake, processes) = prepared_session();
    let session = RpcSession::start(
        package,
        handshake,
        RpcLimits::default(),
        &processes,
        Arc::new(Traced(trace.clone())),
    )
    .await
    .unwrap();
    (cache, Arc::new(session))
}

#[tokio::test]
async fn trace_counts_next_and_never_records_rpc_contents_or_handles() {
    let trace = TraceContext::new("trace-next");
    let (_cache, session) = session(&trace).await;
    let context = session.context(Stage::Request, Duration::from_secs(2));
    let scope_id = context.resource_scope_id.clone();
    session
        .call(
            "callback_method",
            context,
            json!({"method":NEXT_METHOD,"secret":"do-not-record"}),
            b"do-not-record".to_vec(),
        )
        .await
        .unwrap();
    let snapshot = trace.snapshot().unwrap();
    let events = snapshot["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["attemptIndex"], 2);
    assert_eq!(events[0]["stage"], "plugin.call");
    let data = &events[0]["data"];
    assert_eq!(data["instanceId"], "test-instance");
    assert_eq!(data["outcome"], "ok");
    assert_eq!(data["stage"], "request");
    assert_eq!(data["callbacks"], 1);
    assert_eq!(data["requestBytes"], 13);
    assert!(data["nextUs"].as_u64().unwrap() > 0);
    assert_eq!(data["callbackUs"], data["nextUs"]);
    assert!(data["durationUs"].as_u64().unwrap() >= data["callbackUs"].as_u64().unwrap());
    for forbidden in ["do-not-record", &scope_id, "callback_method"] {
        assert!(!snapshot.to_string().contains(forbidden));
    }
    session.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn trace_separates_cancel_timeout_and_stream_terminal_outcomes() {
    let trace = TraceContext::new("trace-terminal");
    let (_cache, session) = session(&trace).await;
    let context = || session.context(Stage::Request, Duration::from_secs(2));
    let mut call = Box::pin(session.call("hang", context(), json!({}), vec![]));
    assert!(futures::poll!(&mut call).is_pending());
    drop(call);
    assert!(matches!(
        session
            .call(
                "hang",
                session.context(Stage::Request, Duration::from_millis(25)),
                json!({}),
                vec![]
            )
            .await,
        Err(RpcError::Timeout)
    ));
    let mut stream = session
        .call_stream("stream_single", context(), json!({}), vec![])
        .await
        .unwrap();
    assert_eq!(stream.next().await.unwrap().unwrap().len(), 8192);
    assert!(stream.next().await.unwrap().is_none());
    drop(stream);
    let mut stream = session
        .call_stream("stream_partial_error", context(), json!({}), vec![])
        .await
        .unwrap();
    assert!(stream.next().await.is_err());
    drop(stream);
    drop(
        session
            .call_stream("stream", context(), json!({}), vec![])
            .await
            .unwrap(),
    );
    let snapshot = trace.snapshot().unwrap();
    let events = snapshot["events"].as_array().unwrap();
    let outcomes: Vec<_> = events
        .iter()
        .map(|event| event["data"]["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(
        outcomes,
        [
            "cancelled",
            "timeout",
            "streaming",
            "streaming",
            "streaming"
        ]
    );
    assert_eq!(snapshot["totalEvents"], 8);
    assert!(events.iter().all(|event| event["stage"] == "plugin.call"));
    for (event, terminal) in events[2..].iter().zip(["ok", "timeout", "cancelled"]) {
        let phases = event["phases"].as_array().unwrap();
        assert_eq!(phases.len(), 1);
        assert_eq!(phases[0]["stage"], "plugin.stream");
        assert_eq!(phases[0]["data"]["outcome"], terminal);
        assert_eq!(phases[0]["sequence"], event["lastSequence"]);
        assert_eq!(phases[0]["elapsedMs"], event["lastElapsedMs"]);
        assert!(phases[0]["data"].get("spanId").is_none());
    }
    assert_eq!(events[2]["phases"][0]["data"]["responseBytes"], 8192);
    assert_eq!(events[3]["phases"][0]["data"]["responseBytes"], 0);
    session.shutdown(Duration::from_secs(1)).await;
}
