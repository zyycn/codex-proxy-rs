//! Codex HTTP 响应压缩协商与流式解码

use async_compression::tokio::bufread::{GzipDecoder, ZstdDecoder};
use futures::TryStreamExt;
use reqwest::{
    Body, Client, Request, Response, ResponseBuilderExt,
    header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, HeaderValue, RANGE},
};
use tokio_util::io::{ReaderStream, StreamReader};

use super::{CodexBackendClient, CodexClientError, CodexClientResult};

impl CodexBackendClient {
    pub(super) async fn execute_encoded(
        &self,
        client: &Client,
        mut request: Request,
        transport_error: fn(reqwest::Error) -> CodexClientError,
    ) -> CodexClientResult<Response> {
        let headers = request.headers_mut();
        if !headers.contains_key(RANGE) {
            headers
                .entry(ACCEPT_ENCODING)
                .or_insert(HeaderValue::from_static("zstd,gzip"));
        }
        self.execute_http(client, request, transport_error)
            .await
            .map(decode)
    }

    pub(super) async fn send_encoded(
        &self,
        request: reqwest::RequestBuilder,
    ) -> CodexClientResult<Response> {
        let (client, request) = request.build_split();
        self.execute_encoded(
            &client,
            request.map_err(CodexClientError::HttpJson)?,
            CodexClientError::HttpJson,
        )
        .await
    }
}

fn decode(mut response: Response) -> Response {
    let gzip = match response.headers().get(CONTENT_ENCODING) {
        Some(value) if value == "gzip" => true,
        Some(value) if value == "zstd" => false,
        _ => return response,
    };
    // reqwest 转为 http::Response 时会丢掉最终 URL，诊断与 Cookie 归属仍需使用它
    let builder = http::Response::builder()
        .url(response.url().clone())
        .status(response.status())
        .version(response.version());
    let mut headers = std::mem::take(response.headers_mut());
    headers.remove(CONTENT_ENCODING);
    headers.remove(CONTENT_LENGTH);
    let extensions = std::mem::take(response.extensions_mut());
    let reader = StreamReader::new(response.bytes_stream().map_err(std::io::Error::other));
    // 持续读到 HTTP 正文结束，避免首个压缩帧结束时提前丢弃连接
    let body = if gzip {
        let mut decoder = GzipDecoder::new(reader);
        decoder.multiple_members(true);
        Body::wrap_stream(ReaderStream::new(decoder))
    } else {
        let mut decoder = ZstdDecoder::new(reader);
        decoder.multiple_members(true);
        Body::wrap_stream(ReaderStream::new(decoder))
    };
    let mut decoded = builder.body(body).expect("valid upstream response parts");
    *decoded.headers_mut() = headers;
    decoded.extensions_mut().extend(extensions);
    decoded.into()
}
