//! 端点输入由真实插件按需拉取，错误、EOF 和取消均须释放一次性上传流

use std::time::Duration;

use bytes::Bytes;
use futures::{StreamExt as _, stream};
use gateway_core::{
    event::GatewayEvent,
    operation::{HttpUploadError, RawHttpPayload},
};
use gateway_plugin_sdk::call::provider::{ENDPOINT_READ, EndpointChunk};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::{
    adapter::provider::endpoints::{config, execute},
    generation::setup_provider_pool,
};

fn configuration(response: &Value) -> Value {
    let mut config = config(
        json!([
            {"method":"POST","path":"/upload","operation":"vendor.upload"},
            {"method":"GET","path":"/socket","operation":"vendor.socket","websocket":true}
        ]),
        json!({"vendor.upload":response,"vendor.socket":response}),
    );
    config["provider_registration"]["authentication_kinds"] = json!([]);
    config
}

fn payload() -> RawHttpPayload {
    RawHttpPayload::new("provider-http", Bytes::new()).unwrap()
}

#[tokio::test]
async fn oversized_http_chunk_is_split_before_polling_the_next_chunk() {
    let config = configuration(&json!({
        "echo":true,"cost_usd":"0",
        "probes":[
            {"method":ENDPOINT_READ,"params":{"unexpected":true},"expected_error_code":"invalid_input"},
            {"method":ENDPOINT_READ,"params":{},"body":"unexpected","expected_error_code":"invalid_input"}
        ]
    }));
    let (_cache, _store, runtime, _ports) = setup_provider_pool(config, 0).await;
    let mut bytes = vec![0xfa; EndpointChunk::MAX_BYTES];
    bytes.extend_from_slice(b"tail");
    let input = payload().with_upload(
        stream::iter([Ok(Bytes::from(bytes)), Ok(Bytes::from_static(b"last"))]).boxed(),
    );
    let original = input.clone();
    let mut result = execute(&runtime, "POST", "/upload", false, input)
        .await
        .unwrap();
    let mut output = Vec::new();
    while let Some(event) = result.next().await {
        if let Some(wire) = event.unwrap().wire_event() {
            output.push(wire.raw_http_body_bytes().unwrap().clone());
        }
    }
    assert!(original.upload().unwrap().take().is_none());
    assert_eq!(output.len(), 3);
    assert_eq!(output[0].len(), EndpointChunk::MAX_BYTES);
    assert!(output[0].iter().all(|byte| *byte == 0xfa));
    assert_eq!(output[1], "tail");
    assert_eq!(output[2], "last");
    runtime.shutdown().await;
}

#[tokio::test]
async fn upload_error_and_invalid_websocket_messages_are_terminal_for_the_reader() {
    let probe = json!({"method":ENDPOINT_READ,"params":{},"expected_error_code":"invalid_input"});
    let config = configuration(&json!({"probes":[probe,probe],"cost_usd":"0"}));
    let (_cache, _store, runtime, _ports) = setup_provider_pool(config, 0).await;
    for (websocket, first) in [
        (false, Err(HttpUploadError::TooLarge)),
        (false, Err(HttpUploadError::Invalid("malformed body"))),
        (true, Ok(Bytes::new())),
        (true, Ok(Bytes::from_static(&[3, 1]))),
        (true, Ok(Bytes::from_static(&[1, 0xff]))),
    ] {
        let (method, path) = if websocket {
            ("GET", "/socket")
        } else {
            ("POST", "/upload")
        };
        let input = payload()
            .with_upload(stream::iter([first, Ok(Bytes::from_static(&[2, 1, 2]))]).boxed());
        let mut result = execute(&runtime, method, path, websocket, input)
            .await
            .unwrap();
        let mut complete = false;
        while let Some(event) = result.next().await {
            complete |= event
                .unwrap()
                .canonical_facts()
                .iter()
                .any(|fact| matches!(fact, GatewayEvent::Completed(_)));
        }
        assert!(complete);
    }
    runtime.shutdown().await;
}

#[tokio::test]
async fn dropping_an_endpoint_during_read_releases_the_client_upload() {
    let config = configuration(&json!({"echo":true,"cost_usd":"0"}));
    let (_cache, _store, runtime, _ports) = setup_provider_pool(config, 0).await;
    let (started, reading) = oneshot::channel();
    let (mut upstream, wait) = oneshot::channel();
    let body = payload().with_upload(
        stream::once(async move {
            started.send(()).unwrap();
            wait.await.unwrap()
        })
        .boxed(),
    );
    let mut result = execute(&runtime, "POST", "/upload", false, body)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            ready = reading => ready.unwrap(),
            () = async {
                while let Some(event) = result.next().await {
                    event.unwrap();
                }
            } => panic!("endpoint finished before reading its input"),
        }
        drop(result);
        upstream.closed().await;
    })
    .await
    .unwrap();
    runtime.shutdown().await;
}
