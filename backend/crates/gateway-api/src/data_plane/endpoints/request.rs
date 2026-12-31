//! 按当前请求预算传递原始上传字节，仅需要按正文选模型时解码

use axum::{
    body::{Body, Bytes},
    extract::Query,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use futures::{StreamExt as _, stream::BoxStream};
use gateway_core::operation::HttpUploadError;
use http_body::Body as _;
use serde::Deserialize;

use crate::data_plane::{
    body::{RequestDecodeError, decompress_request_body},
    error::{openai_error_response, protocol_error_response},
};

type Upload = BoxStream<'static, Result<Bytes, HttpUploadError>>;

#[derive(Deserialize)]
struct Selection {
    model: String,
}

/// 握手查询只用于选路，原始查询串在执行请求中独立保留
pub(super) fn websocket_model(uri: &Uri) -> Option<String> {
    Query::<Selection>::try_from_uri(uri)
        .ok()
        .map(|Query(selection)| selection.model)
        .filter(|model| !model.trim().is_empty())
}

pub(super) fn invalid_model_query() -> Response {
    openai_error_response(
        StatusCode::BAD_REQUEST,
        "WebSocket request requires a single non-empty model query parameter.",
        "invalid_request_error",
        "invalid_model",
    )
    .into_response()
}

pub(super) async fn read(
    body: Body,
    headers: &HeaderMap,
    mut remaining: usize,
    needs_model: bool,
) -> Result<(Option<String>, Option<Upload>), Response> {
    if body.size_hint().lower() > remaining as u64
        || headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
            .is_some_and(|length| length > remaining as u64)
    {
        return Err(too_large());
    }
    if needs_model {
        // 在选定平台前校验整个顶层对象，拒绝重复 model，不能只信任上传前缀
        let bytes = axum::body::to_bytes(body, remaining)
            .await
            .map_err(|error| {
                use std::error::Error as _;
                if error
                    .source()
                    .is_some_and(|e| e.is::<http_body_util::LengthLimitError>())
                {
                    too_large()
                } else {
                    super::invalid_request()
                }
            })?;
        let decoded = decompress_request_body(&bytes, headers, remaining).map_err(|error| {
            let status = if matches!(error, RequestDecodeError::DecompressedBodyTooLarge { .. }) {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            protocol_error_response(status, error.protocol_body())
        })?;
        let selection = decoded
            .trim_ascii_start()
            .strip_prefix(b"{")
            .and_then(|_| serde_json::from_slice::<Selection>(&decoded).ok())
            .ok_or_else(|| {
                openai_error_response(
                    StatusCode::BAD_REQUEST,
                    "Request must be a JSON object with a single string model field.",
                    "invalid_request_error",
                    "invalid_model",
                )
                .into_response()
            })?;
        // 不重新编码正文，大块数据由回调按帧分段，避免挤占 RPC 控制帧
        return Ok((
            Some(selection.model),
            Some(futures::stream::once(async move { Ok(bytes) }).boxed()),
        ));
    }
    if body.is_end_stream() {
        return Ok((None, None));
    }
    let stream = async_stream::try_stream! {
        let mut body = body.into_data_stream();
        while let Some(frame) = body.next().await {
            let bytes = frame.map_err(|_| HttpUploadError::Invalid("Failed to read the request body."))?;
            if !bytes.is_empty() {
                remaining = remaining.checked_sub(bytes.len()).ok_or(HttpUploadError::TooLarge)?;
                yield bytes;
            }
        }
    };
    Ok((None, Some(stream.boxed())))
}

fn too_large() -> Response {
    openai_error_response(
        StatusCode::PAYLOAD_TOO_LARGE,
        "Request body is too large.",
        "invalid_request_error",
        "request_too_large",
    )
    .into_response()
}
