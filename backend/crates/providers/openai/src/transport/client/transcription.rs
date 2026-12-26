//! ChatGPT 听写的单文件上传协议与账号请求身份

use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{CodexBackendClient, CodexClientResult, CodexRequestContext, EndpointResponse};
use crate::transport::{TRANSCRIBE_PATH, endpoint_url};

pub(crate) struct Transcription {
    extension: String,
    mime: String,
    language: Option<String>,
}

impl Transcription {
    pub(crate) fn from_context(context: &Map<String, Value>) -> Self {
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
            extension: extension.to_owned(),
            mime: mime.to_owned(),
            language: context
                .get("language")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }

    fn multipart(&self, audio: &[u8]) -> CodexClientResult<(HeaderValue, Bytes)> {
        let boundary = Uuid::new_v4().simple().to_string();
        let content_type =
            HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))?;
        let mut body = Vec::with_capacity(audio.len() + 384);
        if let Some(language) = &self.language {
            body.extend_from_slice(format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{language}\r\n"
            ).as_bytes());
        }
        body.extend_from_slice(format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.{}\"\r\nContent-Type: {}\r\n\r\n",
            self.extension, self.mime,
        ).as_bytes());
        body.extend_from_slice(audio);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        Ok((content_type, body.into()))
    }
}

impl CodexBackendClient {
    pub(crate) async fn post_transcription(
        &self,
        upload: &Transcription,
        audio: &[u8],
        passthrough: &HeaderMap,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<EndpointResponse> {
        let profile = self.profile.snapshot();
        let mut headers = self.transcription_request_headers(&profile, context, passthrough)?;
        let (content_type, body) = upload.multipart(audio)?;
        self.finish_endpoint_headers(&mut headers, content_type, None, context)?;
        self.apply_header_privacy(&mut headers)?;
        let url = endpoint_url(&self.base_url, TRANSCRIBE_PATH);
        self.send_json_endpoint(url, headers, body, false, context, true)
            .await
    }
}
