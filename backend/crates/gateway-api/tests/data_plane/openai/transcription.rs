//! 听写表单转换、返回格式、身份隔离与错误交付

use axum::{
    body::{Body, Bytes, to_bytes},
    http::{Request, StatusCode, header::CONTENT_TYPE},
};
use gateway_core::operation::Operation;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::live::{LIVE_KEY, LiveCapture};
use crate::data_plane::api_router;

const PATH: &str = "/v1/audio/transcriptions";

fn upload(files: &[&[u8]], fields: &[(&str, &str)]) -> Request<Body> {
    let mut data = Vec::new();
    for &(name, value) in fields {
        data.extend_from_slice(
            format!(
                "--client\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    for file in files {
        data.extend_from_slice(b"--client\r\nContent-Disposition: form-data; name=\"file\"; filename=\"private.wav\"\r\nContent-Type: application/octet-stream\r\n\r\n");
        data.extend_from_slice(file);
        data.extend_from_slice(b"\r\n");
    }
    data.extend_from_slice(b"--client--\r\n");
    Request::post(PATH)
        .header("authorization", format!("Bearer {LIVE_KEY}"))
        .header(CONTENT_TYPE, "multipart/form-data; boundary=client")
        .body(Body::from(data))
        .unwrap()
}

#[tokio::test]
async fn transcription_sends_only_audio_and_language_and_returns_only_text() {
    let text = " 听写\n第二行 🎤 ";
    let response = json!({"text":text,"asset_pointer":"private","conversation_detail_metadata":{"id":"foreign"}});
    let capture = LiveCapture::with_json(response.to_string().into());
    let app = api_router(capture.clone()).await;
    let audio = vec![0xff; 2 * 1024 * 1024 + 1];
    for format in [None, Some("json"), Some("text")] {
        let mut fields = vec![
            ("language", "zh"),
            ("model", "whisper-1"),
            ("prompt", "secret"),
        ];
        if let Some(format) = format {
            fields.push(("response_format", format));
        }
        let result = app
            .clone()
            .oneshot(upload(&[&audio], &fields))
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::OK);
        assert!(result.headers().contains_key("x-gateway-request-id"));
        let mime = result.headers()[CONTENT_TYPE].clone();
        let bytes = to_bytes(result.into_body(), 1024).await.unwrap();
        if format == Some("text") {
            assert_eq!(mime, "text/plain; charset=utf-8");
            assert_eq!(&bytes[..], text.as_bytes());
        } else {
            assert_eq!(mime, "application/json");
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({"text":text})
            );
        }
        let (Operation::ProviderHttp(http), meta) = capture.operation().unwrap() else {
            panic!("expected HTTP");
        };
        assert_eq!(meta.endpoint, PATH);
        assert!(!meta.stream);
        assert_eq!(http.endpoint(), "transcribe");
        assert!(http.headers().is_empty());
        assert_eq!(http.payload().body().as_ref(), audio.as_slice());
        let context = http.payload().context();
        assert_eq!(context["file_extension"], "wav");
        assert_eq!(context["file_type"], "application/octet-stream");
        assert_eq!(context["language"], "zh");
        let encoded = serde_json::to_string(context).unwrap();
        for secret in ["private", "secret", "whisper-1", "response_format"] {
            assert!(!encoded.contains(secret));
        }
    }
}

#[tokio::test]
async fn transcription_rejects_invalid_uploads_before_execution() {
    let capture = LiveCapture::new();
    let app = api_router(capture.clone()).await;
    let result = app
        .clone()
        .oneshot(Request::post(PATH).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(result.status(), StatusCode::UNAUTHORIZED);
    for request in [
        upload(&[], &[("language", "en")]),
        upload(&[b""], &[]),
        upload(&[b"a", b"b"], &[]),
        upload(&[b"a"], &[("language", "en"), ("language", "zh")]),
        upload(&[b"a"], &[("conversation_id", "foreign")]),
        upload(&[b"a"], &[("response_format", "srt")]),
        upload(&[b"a"], &[("stream", "true")]),
        Request::post(PATH)
            .header("authorization", format!("Bearer {LIVE_KEY}"))
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap(),
    ] {
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        assert!(capture.operation().is_none());
    }
}

#[tokio::test]
async fn transcription_rejects_success_without_a_string_transcript() {
    let capture = LiveCapture::with_json(Bytes::from_static(
        br#"{"text":null,"asset_pointer":"private"}"#,
    ));
    let result = api_router(capture)
        .await
        .oneshot(upload(&[b"audio"], &[]))
        .await
        .unwrap();
    assert_eq!(result.status(), StatusCode::BAD_GATEWAY);
    let body = to_bytes(result.into_body(), 1024).await.unwrap();
    assert!(!String::from_utf8_lossy(&body).contains("private"));
}

#[tokio::test]
async fn transcription_allows_empty_plain_text_for_silence() {
    let capture = LiveCapture::with_json(Bytes::from_static(br#"{"text":""}"#));
    let result = api_router(capture)
        .await
        .oneshot(upload(&[b"silence"], &[("response_format", "text")]))
        .await
        .unwrap();
    assert_eq!(result.status(), StatusCode::OK);
    assert_eq!(result.headers()[CONTENT_TYPE], "text/plain; charset=utf-8");
    assert!(to_bytes(result.into_body(), 1024).await.unwrap().is_empty());
}
