//! 验证连接内续接失败时，插件可以在没有连接对象的情况下放弃旧会话

use super::session;
use gateway_plugin_sdk::{
    ErrorCode, Frame, Message, PluginFault, SendState,
    call::upstream_adapter::{self as adapter, UpstreamWebSocketRequest},
    client::{
        CallFuture, CallReply, PluginCall, PluginHandler, UpstreamWebSocketUpgrade, write_frame,
    },
};
use serde_json::json;

struct Recover;

impl PluginHandler for Recover {
    fn call(&self, call: PluginCall) -> CallFuture<'_> {
        Box::pin(async move {
            let request = UpstreamWebSocketRequest {
                path: "responses".into(),
                query: vec![],
                headers: vec![],
            };
            let Err(fault) = call.host.upstream().websocket(request.clone()).await else {
                panic!("原连接已失效");
            };
            assert_eq!(fault.code, ErrorCode::Rejected);
            assert_eq!(fault.send_state, SendState::NotSent);
            assert_eq!(
                fault.details.unwrap()["reason"],
                adapter::CONTINUATION_CONNECTION_UNAVAILABLE
            );
            call.host.upstream().close_websocket().await?;
            let UpstreamWebSocketUpgrade::Connected { .. } =
                call.host.upstream().websocket(request).await?
            else {
                panic!("新握手应当成功");
            };
            Ok(CallReply::unary(json!({}), vec![]))
        })
    }
}

#[tokio::test]
async fn unavailable_continuation_can_be_released_before_opening_a_new_socket() {
    let (mut host, task) = session::start_session(Recover).await;
    session::send_call(&mut host, 1, "recover", json!({}), vec![]).await;
    for (step, expected) in [
        adapter::WEBSOCKET_OPEN,
        adapter::WEBSOCKET_CLOSE,
        adapter::WEBSOCKET_OPEN,
    ]
    .into_iter()
    .enumerate()
    {
        let frame = session::receive(&mut host).await;
        let Message::Callback {
            id, method, params, ..
        } = frame.message
        else {
            panic!("缺少 WebSocket 回调");
        };
        assert_eq!(method, expected);
        assert!(frame.payload.is_empty());
        let message = match step {
            0 => {
                let mut error = PluginFault::new(ErrorCode::Rejected, "closed");
                error.details = Some(json!({"reason": "continuation_connection_unavailable"}));
                Message::Error { id, error }
            }
            1 => {
                assert_eq!(params, json!({}));
                Message::Result {
                    id,
                    result: json!({}),
                }
            }
            _ => Message::Result {
                id,
                result: json!({
                    "status": 101, "http_version": "HTTP/1.1", "headers": [], "stream": null, "trailers": []
                }),
            },
        };
        write_frame(&mut host.writer, &Frame::control(message))
            .await
            .unwrap();
    }
    let message = session::receive(&mut host).await.message;
    assert!(
        matches!(message, Message::Result { id: 1, .. }),
        "{message:?}"
    );
    session::shutdown(&mut host, task).await;
}
