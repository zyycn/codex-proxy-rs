//! ChatGPT 听写表单的原样发送与单次上传约束

use bytes::Bytes;
use futures::StreamExt;
use gateway_core::{
    error::{ProviderError, ProviderErrorKind},
    operation::{HttpUpload, HttpUploadError, ProviderHttpRequest},
    upstream::UpstreamSendState,
};
use reqwest::header::{HeaderMap, HeaderValue};

use super::json::EndpointMode;
use super::{
    CodexBackendClient, CodexClientError, CodexClientResult, CodexRequestContext, EndpointResponse,
};
use crate::transport::{TRANSCRIBE_PATH, endpoint_url};

pub(crate) struct Transcription {
    content_type: HeaderValue,
    upload: Option<HttpUpload>,
}

impl Transcription {
    pub(crate) fn is_streaming(&self) -> bool {
        self.upload.is_some()
    }

    pub(crate) fn from_request(request: &ProviderHttpRequest) -> Option<Self> {
        let [header] = request.headers() else {
            return None;
        };
        if !header.name().eq_ignore_ascii_case("content-type") {
            return None;
        }
        Some(Self {
            content_type: HeaderValue::from_maybe_shared(header.value().clone()).ok()?,
            upload: request.payload().upload().cloned(),
        })
    }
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
        body: Bytes,
        passthrough: &HeaderMap,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<EndpointResponse> {
        let profile = self.profile.snapshot();
        let mut headers = self.transcription_request_headers(&profile, context, passthrough)?;
        self.finish_endpoint_headers(&mut headers, upload.content_type.clone(), None, context)?;
        self.apply_header_privacy(&mut headers)?;
        let url = endpoint_url(&self.base_url, TRANSCRIBE_PATH);
        let Some(tail) = &upload.upload else {
            let request = self.prepare_http_request(url, headers, body).await?;
            return self
                .send_endpoint(request, EndpointMode::Transcription, context)
                .await;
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
        let (done, mut completion) = tokio::sync::oneshot::channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let stream = async_stream::stream! {
            yield Ok(body);
            while let Some(frame) = tail.next().await {
                match frame {
                    Ok(chunk) => yield Ok(chunk),
                    Err(error) => {
                        let _ = done.send(Err(error));
                        yield Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
                        return;
                    }
                }
            }
            let _ = done.send(Ok(()));
        };
        let request = self
            .client
            .post(url)
            .headers(headers)
            .body(reqwest::Body::wrap_stream(
                stream.take_until(cancel.cancelled_owned()),
            ))
            .build()?;
        let response = self
            .send_endpoint(request, EndpointMode::Transcription, context)
            .await;
        // 只有完整读取受限的请求正文，才可接受上游成功响应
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
