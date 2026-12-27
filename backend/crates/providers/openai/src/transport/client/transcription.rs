//! ChatGPT 听写的单文件上传协议与账号请求身份

use bytes::Bytes;
use futures::StreamExt;
use gateway_core::{
    error::{ProviderError, ProviderErrorKind},
    operation::{HttpUpload, HttpUploadError, HttpUploadFrame, RawHttpPayload},
    upstream::UpstreamSendState,
};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::Value;
use uuid::Uuid;

use super::{
    CodexBackendClient, CodexClientError, CodexClientResult, CodexRequestContext, EndpointResponse,
};
use crate::transport::{TRANSCRIBE_PATH, endpoint_url};

pub(crate) struct Transcription {
    extension: String,
    mime: String,
    language: Option<String>,
    upload: Option<HttpUpload>,
}

impl Transcription {
    pub(crate) fn is_streaming(&self) -> bool {
        self.upload.is_some()
    }

    pub(crate) fn from_payload(payload: &RawHttpPayload) -> Self {
        let context = payload.context();
        // SDK 常用 application/octet-stream，浏览器 Blob 则可能只有 MIME
        let mime = context
            .get("file_type")
            .and_then(Value::as_str)
            .filter(|v| HeaderValue::from_str(v).is_ok())
            .unwrap_or("application/octet-stream");
        let extension = context
            .get("file_extension")
            .and_then(Value::as_str)
            .or_else(|| match mime {
                "audio/mpeg" => Some("mp3"),
                "audio/mp4" => Some("m4a"),
                "audio/x-wav" => Some("wav"),
                _ => mime.strip_prefix("audio/"),
            })
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric()))
            .unwrap_or("bin");
        let mime = if mime == "application/octet-stream" {
            match extension.to_ascii_lowercase().as_str() {
                "mp3" | "mpeg" | "mpga" => "audio/mpeg",
                "mp4" | "m4a" => "audio/mp4",
                "wav" => "audio/wav",
                "ogg" => "audio/ogg",
                "flac" => "audio/flac",
                "webm" => "audio/webm",
                _ => mime,
            }
        } else {
            mime
        };
        Self {
            upload: payload.upload().cloned(),
            extension: extension.to_owned(),
            mime: mime.to_owned(),
            language: context
                .get("language")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }

    fn prefix(&self, boundary: &str) -> String {
        let mut prefix = String::new();
        if let Some(language) = &self.language {
            prefix.push_str(&language_field(boundary, language));
            prefix.push_str("\r\n");
        }
        prefix.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.{}\"\r\nContent-Type: {}\r\n\r\n",
            self.extension, self.mime,
        ));
        prefix
    }
}

fn language_field(boundary: &str, language: &str) -> String {
    format!("--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{language}")
}

fn upload_failure(error: HttpUploadError) -> CodexClientError {
    let invalid = |message| {
        ProviderError::invalid_request_with_send_state(message, UpstreamSendState::Ambiguous)
    };
    let error = match error {
        HttpUploadError::Invalid(message) => invalid(message),
        HttpUploadError::TooLarge => invalid("Transcription request is too large.")
            .with_request_details("request_too_large", None),
    };
    CodexClientError::Outbound(Box::new(error.with_retry_prohibited()))
}

impl CodexBackendClient {
    pub(crate) async fn post_transcription(
        &self,
        upload: &Transcription,
        audio: &Bytes,
        passthrough: &HeaderMap,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<EndpointResponse> {
        let profile = self.profile.snapshot();
        let mut headers = self.transcription_request_headers(&profile, context, passthrough)?;
        let boundary = Uuid::new_v4().simple().to_string();
        let content_type =
            HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))?;
        self.finish_endpoint_headers(&mut headers, content_type, None, context)?;
        self.apply_header_privacy(&mut headers)?;
        let url = endpoint_url(&self.base_url, TRANSCRIBE_PATH);
        let prefix = upload.prefix(&boundary);
        let suffix = format!("\r\n--{boundary}--\r\n");
        let Some(tail) = &upload.upload else {
            let mut body = Vec::with_capacity(prefix.len() + audio.len() + suffix.len());
            body.extend_from_slice(prefix.as_bytes());
            body.extend_from_slice(audio);
            body.extend_from_slice(suffix.as_bytes());
            let request = self.prepare_http_request(url, headers, body.into()).await?;
            return self.send_json_endpoint(request, false, context, true).await;
        };

        // 不允许不可重放的正文绕过已选中的出站准备链
        let invalid_state = || {
            CodexClientError::Outbound(Box::new(
                ProviderError::new(ProviderErrorKind::Protocol, UpstreamSendState::NotSent)
                    .with_retry_prohibited(),
            ))
        };
        if self.outbound_middleware.is_some() {
            return Err(invalid_state());
        }
        self.apply_peer_route(&url, &mut headers)?;
        let mut tail = tail.take().ok_or_else(invalid_state)?;
        let first = audio.clone();
        let (done, mut completion) = tokio::sync::oneshot::channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let stream = async_stream::stream! {
            yield Ok(Bytes::from(prefix));
            yield Ok(first);
            while let Some(frame) = tail.next().await {
                match frame {
                    Ok(HttpUploadFrame::Data(chunk)) => yield Ok(chunk),
                    Ok(HttpUploadFrame::Fields(fields)) => {
                        if let Some(language) = fields.get("language").and_then(Value::as_str) {
                            yield Ok(Bytes::from(format!("\r\n{}", language_field(&boundary, language))));
                        }
                    }
                    Err(error) => {
                        let _ = done.send(Err(error));
                        yield Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
                        return;
                    }
                }
            }
            let _ = done.send(Ok(()));
            yield Ok(Bytes::from(suffix));
        };
        let request = self
            .client
            .post(url)
            .headers(headers)
            .body(reqwest::Body::wrap_stream(
                stream.take_until(cancel.cancelled_owned()),
            ))
            .build()?;
        let response = self.send_json_endpoint(request, false, context, true).await;
        // 只有上传完整且尾部字段校验成功，才可接受上游成功响应
        match completion.try_recv() {
            Ok(Err(error)) => Err(upload_failure(error)),
            Err(_) if response.is_ok() => Err(CodexClientError::Outbound(Box::new(
                ProviderError::new(ProviderErrorKind::Protocol, UpstreamSendState::Ambiguous)
                    .with_retry_prohibited(),
            ))),
            _ => response,
        }
    }
}
