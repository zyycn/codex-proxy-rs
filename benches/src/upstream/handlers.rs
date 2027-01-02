//! 分派回环上游的 HTTP 与 WebSocket 请求，处理错误注入、流式交付和连接复用

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{StatusCode, Uri},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::{get, post},
};
use futures::StreamExt;
use serde_json::{Value, json};

use super::{
    Args,
    batch::{Account, Turn, Upstream},
    events::wait,
};

pub(super) fn router(config: Args) -> Router {
    let state = Arc::new(Upstream::new(config));
    let route = post(generate).get(|State(state), uri: Uri, ws: WebSocketUpgrade| async move {
        ws.on_upgrade(move |socket| serve_socket(state, uri.path() == "/generate", socket))
    });
    let large = state.config.large_input;
    let app = Router::new()
        .route("/v1/responses", route.clone())
        .route("/a/v1/responses", post(generate))
        .route("/b/v1/responses", post(generate))
        .route("/generate", route)
        .route(
            "/v1/models",
            get(|State(s): State<Arc<Upstream>>| async move {
                Json(json!({"object":"list","data":[{"object":"model","id":s.config.model}]}))
            }),
        )
        .route(
            "/quota",
            get(|| async { Json(json!({"remaining":100000,"sent":0})) }),
        )
        .route(
            "/benchmark/start",
            post(|State(s): State<Arc<Upstream>>| async move { s.start().map(Json) }),
        )
        .route(
            "/benchmark/stats",
            get(|State(s): State<Arc<Upstream>>| async move { Json(s.stats()) }),
        )
        .with_state(state);
    if large {
        app.layer(axum::extract::DefaultBodyLimit::max(
            super::LARGE_INPUT + 1024 * 1024,
        ))
    } else {
        app
    }
}

async fn generate(
    State(state): State<Arc<Upstream>>,
    uri: Uri,
    Json(body): Json<Value>,
) -> Result<Response, StatusCode> {
    let plugin = uri.path() == "/generate";
    let account = match uri.path() {
        "/a/v1/responses" => Some(Account::A),
        "/b/v1/responses" => Some(Account::B),
        _ => None,
    };
    let mut turn = Turn::begin(&state, &body, plugin, None, account)?;
    if turn.reject {
        // 超出默认建议等待上限，让真实网关按过载策略换号
        state.record_error();
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            [("retry-after", "300")],
            Json(json!({"error":{"code":"server_is_overloaded","message":"Benchmark overload"}})),
        )
            .into_response());
    }
    let config = &state.config;
    if config.status != 200 {
        wait(config.first_byte_ms).await;
        state.record_error();
        let status =
            StatusCode::from_u16(config.status).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        return Ok((
            status,
            Json(json!({"error":{"code":"benchmark_failure","message":"Injected HTTP error"}})),
        )
            .into_response());
    }
    if !plugin && body["stream"] == false {
        return Ok(Json(turn.response().await).into_response());
    }
    let stream = turn
        .frames()
        .map(|result| result.map(|frame| Event::default().data(frame)));
    Ok(Sse::new(stream).into_response())
}

async fn serve_socket(state: Arc<Upstream>, plugin: bool, mut socket: WebSocket) {
    let mut previous = String::new();
    while let Some(Ok(message)) = socket.recv().await {
        let Message::Text(data) = message else {
            if matches!(message, Message::Close(_)) {
                return;
            }
            continue;
        };
        let Ok(body) = serde_json::from_str(&data) else {
            return;
        };
        let Ok(turn) = Turn::begin(&state, &body, plugin, Some(&mut previous), None) else {
            return;
        };
        let mut frames = std::pin::pin!(turn.frames());
        loop {
            tokio::select! {
                biased;
                frame = frames.next() => match frame {
                    Some(Ok(text)) => if socket.send(Message::Text(text.into())).await.is_err() { return; },
                    Some(Err(_)) => return,
                    None => break,
                },
                incoming = socket.recv() => match incoming {
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    _ => return,
                }
            }
        }
        // 样例协议通过 EOF 确认生成结束，Responses 原生连接则可复用
        if plugin {
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
    }
}
