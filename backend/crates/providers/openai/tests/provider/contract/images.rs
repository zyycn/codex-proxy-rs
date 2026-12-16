//! Images 流式请求、原生帧、完成用量与失败边界

use super::*;
use gateway_core::event::ProviderEvent;

const REQUEST: &[u8] =
    br#"{ "model":"gpt-image-2","prompt":"a tree","stream":true,"partial_images":1 }"#;
const PREVIEW: &str = "event: image_generation.partial_image\r\ndata: {\"type\":\"image_generation.partial_image\",\"b64_json\":\"AQI=\",\"usage\":{\"total_tokens\":9}}\r\n\r\n";
const COMPLETE: &str = concat!(
    "event: image_generation.completed\ndata: ",
    r#"{"type":"image_generation.completed","b64_json":"AAEC","usage":{"input_tokens":18,"input_tokens_details":{"text_tokens":18,"image_tokens":0},"output_tokens":229,"output_tokens_details":{"text_tokens":0,"image_tokens":229},"total_tokens":247}}"#,
    "\n\n"
);
const DONE: &str = "data: [DONE]\n\n";

async fn run(
    upstream: &str,
    media: &str,
    api_key: bool,
) -> (
    Vec<ProviderEvent>,
    Option<gateway_core::error::ProviderError>,
) {
    let server = MockServer::start().await;
    let store = Arc::new(MemoryAccountStore::default());
    let endpoint = if api_key {
        store
            .seed_api_key(
                "acct_provider_contract",
                format!("{}/v1", server.uri()),
                provider_openai::credential::ResponsesTransport::Http,
            )
            .await;
        "/v1/images/generations"
    } else {
        create_account(&store, "acct_provider_contract").await;
        "/codex/images/generations"
    };
    Mock::given(method("POST"))
        .and(path(endpoint))
        .and(body_bytes(REQUEST.to_vec()))
        .respond_with(ResponseTemplate::new(200).set_body_raw(upstream.as_bytes().to_vec(), media))
        .expect(1)
        .mount(&server)
        .await;
    let mut stream = start(provider_with_base_url(&store, server.uri())).await;
    let mut events = Vec::new();
    let mut failure = None;
    while let Some(event) = stream.next().await {
        match event {
            Ok(event) => events.push(event),
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    server.verify().await;
    (events, failure)
}

async fn start(provider: Arc<CodexProvider>) -> gateway_core::engine::provider::ProviderStream {
    let operation = Operation::GenerateImage(ImageRequest::from_raw_json(
        ImageRequestKind::Generation,
        RawJsonPayload::new("openai", Bytes::from_static(REQUEST)).unwrap(),
    ));
    let request = RequestAttemptContext::new(
        ModelRequestId::new("req_image_stream").unwrap(),
        ClientApiKeyId::new("key_openai_contract").unwrap(),
    )
    .with_middleware(
        None,
        Arc::from([]),
        "/v1/images/generations".to_owned(),
        ClientTransport::HttpSse,
    );
    let stream = provider
        .execute(
            planned_provider_endpoint_request("openai", operation),
            context_for_request(request, CancellationToken::new()),
        )
        .await
        .unwrap();
    assert_eq!(stream.metadata().transport().as_str(), "http_sse");
    stream
}

#[tokio::test]
async fn image_preview_arrives_before_the_rest_of_the_completion_frame() {
    let (head, tail) = COMPLETE.split_at(50);
    let (base, release, _, server) =
        paused_chunked_sse_server(format!("{PREVIEW}{head}"), tail.to_owned()).await;
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_api_key(
            "acct_provider_contract",
            format!("{base}/v1"),
            provider_openai::credential::ResponsesTransport::Http,
        )
        .await;
    let mut stream = start(provider_with_base_url(&store, base)).await;
    let first = timeout(Duration::from_secs(3), async {
        loop {
            let event = stream.next().await.unwrap().unwrap();
            if let Some(bytes) = event.wire_event().and_then(|wire| wire.raw_sse_frame()) {
                return bytes.clone();
            }
        }
    })
    .await
    .expect("preview must not wait for completion");
    assert_eq!(first, PREVIEW);
    release.send(()).unwrap();
    let mut frames = Vec::new();
    while let Some(event) = stream.next().await {
        if let Some(raw) = event
            .unwrap()
            .wire_event()
            .and_then(|wire| wire.raw_sse_frame())
        {
            frames.push(raw.clone());
        }
    }
    assert_eq!(frames, [COMPLETE]);
    server.await.unwrap();
}

#[tokio::test]
async fn image_stream_preserves_frames_and_meters_only_completion() {
    for frames in [vec![PREVIEW, COMPLETE], vec![COMPLETE, DONE]] {
        let (events, failure) =
            run(&frames.concat(), "Text/Event-Stream; charset=utf-8", true).await;
        assert!(failure.is_none(), "{failure:?}");
        let raw = events
            .iter()
            .filter_map(|event| event.wire_event()?.raw_sse_frame())
            .map(|bytes| std::str::from_utf8(bytes).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(raw, frames);
        let facts = events
            .iter()
            .flat_map(ProviderEvent::canonical_facts)
            .collect::<Vec<_>>();
        assert!(matches!(facts.as_slice(), [
            GatewayEvent::Started(_), GatewayEvent::Usage(usage), GatewayEvent::CalculatedCost(_), GatewayEvent::Completed(_)
        ] if usage.total_tokens == Some(247) && usage.image_output_tokens == Some(229)));
    }
}

#[tokio::test]
async fn image_stream_request_can_receive_an_unchanged_json_document() {
    let json = r#"{ "data":[{"b64_json":"AAEC"}], "usage":{"total_tokens":7} }"#;
    let (events, failure) = run(json, "application/json", false).await;
    assert!(failure.is_none());
    assert_eq!(
        events
            .iter()
            .find_map(|event| event.wire_event()?.raw_json_body())
            .unwrap()
            .as_ref(),
        json.as_bytes()
    );
    assert!(
        events.iter().flat_map(ProviderEvent::canonical_facts).any(
            |fact| matches!(fact, GatewayEvent::Usage(usage) if usage.total_tokens == Some(7))
        )
    );
}

#[tokio::test]
async fn image_stream_truncation_is_not_a_success_or_retry() {
    for tail in [
        "",
        DONE,
        "event: image_generation.completed\ndata: {\"b64_json\":\"AQ",
        "event: error\ndata: {\"error\":{\"message\":\"failed\"}}\n\n",
    ] {
        let (events, failure) = run(&format!("{PREVIEW}{tail}"), "text/event-stream", true).await;
        let error = failure.expect("incomplete image");
        assert!(error.retry_is_prohibited());
        assert_eq!(
            error.has_atomic_client_events(),
            tail.starts_with("event: error")
        );
        assert!(
            !events
                .iter()
                .flat_map(ProviderEvent::canonical_facts)
                .any(|fact| matches!(fact, GatewayEvent::Completed(_)))
        );
    }
}
