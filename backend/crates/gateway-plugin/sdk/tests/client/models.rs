//! 模型调用的事件批次、读取取消、预算不足重读和结束回收

use super::session::{receive, reply_callback, send_call, send_control, shutdown, start_session};
use gateway_plugin_sdk::{
    ErrorCode, Message, PluginFault,
    call::{
        host::{self, ModelEventBatch},
        model::{CanonicalEvent, ExecutionEvent},
    },
    client::{CallFuture, CallReply, PluginCall, PluginHandler},
};
use serde_json::json;

struct ModelHandler;
impl PluginHandler for ModelHandler {
    fn call(&self, call: PluginCall) -> CallFuture<'_> {
        Box::pin(async move {
            let models = call.host.models();
            let request = serde_json::from_value(call.params).unwrap();
            let (id, batch) = if call.method == "execute" {
                let (result, batch) = models.execute(request, call.payload).await?;
                (result.request_id, batch)
            } else {
                let mut stream = models.execute_stream(request, call.payload).await?;
                if call.method == "close" {
                    stream.close().await?;
                    stream.close().await?;
                    assert!(stream.read(1024).await?.is_none());
                    return Ok(CallReply::unary(json!({}), Vec::new()));
                }
                assert_eq!(
                    stream.read(1).await.err().unwrap().code,
                    ErrorCode::Capacity
                );
                {
                    let read = stream.read(1024);
                    tokio::pin!(read);
                    std::future::poll_fn(|cx| {
                        assert!(read.as_mut().poll(cx).is_pending());
                        std::task::Poll::Ready(())
                    })
                    .await;
                }
                let batch = stream.read(2048).await?.unwrap();
                assert!(stream.read(2048).await?.is_none());
                assert!(stream.read(2048).await?.is_none());
                stream.close().await?;
                (stream.request_id().to_owned(), batch)
            };
            Ok(CallReply::unary(json!(id), batch.encode().unwrap()))
        })
    }
}

#[tokio::test]
async fn models_decode_complete_batches_and_resume_pending_reads_without_repeating_execution() {
    for method in ["execute", "stream", "close"] {
        let (mut peer, task) = start_session(ModelHandler).await;
        let request = json!({"model":"m","protocol":"openai","operation":"generate","client_key_id":"key_one"});
        send_call(&mut peer, 1, method, request.clone(), b"{}".to_vec()).await;
        let batch = ModelEventBatch {
            events: vec![ExecutionEvent::canonical(CanonicalEvent::TextDelta {
                index: 0,
                text: "delta".into(),
            })],
        }
        .encode()
        .unwrap();
        let opened = if method == "execute" {
            reply_callback(
                &mut peer,
                host::MODEL_EXECUTE,
                json!({"request_id":"child","events":1}),
                batch.clone(),
            )
            .await
        } else {
            reply_callback(
                &mut peer,
                host::MODEL_EXECUTE_STREAM,
                json!({"request_id":"child","stream":"handle"}),
                vec![],
            )
            .await
        };
        assert_eq!(opened.payload, b"{}");
        assert!(
            matches!(opened.message,Message::Callback{parent_id:1,params,..} if params==request)
        );
        if method == "stream" {
            let Message::Callback {
                id, method, params, ..
            } = receive(&mut peer).await.message
            else {
                panic!("应读取模型事件")
            };
            assert_eq!(method, host::MODEL_STREAM_READ);
            assert_eq!(params, json!({"stream":"handle","maximum_bytes":1}));
            send_control(
                &mut peer,
                Message::Error {
                    id,
                    error: PluginFault::new(ErrorCode::Capacity, "event too large"),
                },
            )
            .await;
            let read = reply_callback(
                &mut peer,
                host::MODEL_STREAM_READ,
                json!({"end":false,"events":1}),
                batch.clone(),
            )
            .await;
            assert!(
                matches!(read.message, Message::Callback{params,..} if params["maximum_bytes"]==1024)
            );
            reply_callback(
                &mut peer,
                host::MODEL_STREAM_READ,
                json!({"end":true,"events":0}),
                vec![],
            )
            .await;
        } else if method == "close" {
            let close =
                reply_callback(&mut peer, host::MODEL_STREAM_CLOSE, json!({}), vec![]).await;
            assert!(
                matches!(close.message, Message::Callback{params,..} if params["stream"]=="handle")
            );
        }
        let reply = receive(&mut peer).await;
        if method == "close" {
            assert!(matches!(reply.message, Message::Result { id: 1, .. }));
        } else {
            assert!(matches!(reply.message,Message::Result{id:1,result} if result=="child"));
            assert_eq!(reply.payload, batch);
        }
        shutdown(&mut peer, task).await;
    }
}

#[tokio::test]
async fn model_batch_count_must_match_execution_metadata() {
    let (mut peer, task) = start_session(ModelHandler).await;
    let request =
        json!({"model":"m","protocol":"openai","operation":"generate","client_key_id":"key_one"});
    send_call(&mut peer, 1, "execute", request, b"{}".to_vec()).await;
    reply_callback(
        &mut peer,
        host::MODEL_EXECUTE,
        json!({"request_id":"child","events":1}),
        ModelEventBatch::default().encode().unwrap(),
    )
    .await;
    assert!(
        matches!(receive(&mut peer).await.message,Message::Error{id:1,error} if error.code==ErrorCode::InvalidInput)
    );
    shutdown(&mut peer, task).await;
}
