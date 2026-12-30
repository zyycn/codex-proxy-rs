//! Responses HTTP 正文接收，在鉴权后为分块上传的长字符串建立索引

use std::{
    borrow::Cow,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    http::HeaderMap,
};
use gateway_protocol::request::{JsonBodyBuffer, StringDigests};
use http_body::Body as _;
use http_body_util::BodyExt as _;
use zstd::stream::raw::{DParameter, Decoder, Operation as _};

use crate::data_plane::body::{MAX_ZSTD_WINDOW_LOG, RequestDecodeError, RequestEncoding};

type Received = (Bytes, Option<Arc<StringDigests>>);

enum Upload {
    Buffered(Bytes, RequestEncoding),
    Streamed(JsonBodyBuffer),
}

#[derive(Default)]
struct Progress {
    encoded: usize,
    processing: Duration,
}

pub(super) async fn receive(
    body: Body,
    headers: &HeaderMap,
    limit: usize,
    started: Option<Instant>,
) -> Result<Received, RequestDecodeError> {
    let encoding = RequestEncoding::from_headers(headers);
    let label = encoding
        .as_ref()
        .map_or("other", |encoding| encoding.as_str());
    let mut progress = Progress::default();
    let received = match encoding {
        Ok(encoding) => read_upload(body, encoding, limit, &mut progress).await,
        Err(error) => Err(error),
    };
    tracing::info!(target: "request_trace", stage = "http.body.received",
        receive_ms = started.map(|start| start.elapsed().as_millis()),
        encoded_bytes = progress.encoded, content_encoding = label,
        accepted = received.is_ok(), "HTTP request body reception finished");

    let result = received.and_then(|upload| match upload {
        Upload::Streamed(output) => Ok(output.finish()),
        Upload::Buffered(bytes, encoding) => {
            let start = Instant::now();
            let plain = encoding.decompress(&bytes, limit);
            progress.processing += start.elapsed();
            let decoded = match plain? {
                Cow::Owned(decoded) => Bytes::from(decoded),
                Cow::Borrowed(_) => bytes,
            };
            Ok((decoded, None))
        }
    });
    tracing::info!(target: "request_trace", stage = "http.body.decompressed",
        decompress_ms = progress.processing.as_millis(),
        decoded_bytes = result.as_ref().ok().map(|(bytes,_)| bytes.len()),
        accepted = result.is_ok(), "HTTP request body decompressed");
    result
}

async fn read_upload(
    mut body: Body,
    encoding: RequestEncoding,
    limit: usize,
    progress: &mut Progress,
) -> Result<Upload, RequestDecodeError> {
    let upper = body
        .size_hint()
        .upper()
        .and_then(|n| usize::try_from(n).ok());
    if matches!(encoding, RequestEncoding::Gzip | RequestEncoding::Deflate)
        || (encoding == RequestEncoding::Identity && upper.is_some_and(|n| n < 128 * 1024))
    {
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .map_err(|_| RequestDecodeError::MalformedJson)?;
        progress.encoded = bytes.len();
        return Ok(Upload::Buffered(bytes, encoding));
    }

    let mut output = JsonBodyBuffer::default();
    let mut decoder = None;
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame
            .map_err(|_| RequestDecodeError::MalformedJson)?
            .into_data()
        else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        if progress.encoded == 0 {
            // 单帧没有可重叠的上传时间，直接复用已有正文
            if body.is_end_stream() {
                progress.encoded = data.len();
                return Ok(Upload::Buffered(data, encoding));
            }
            if encoding == RequestEncoding::Zstd {
                decoder = Some(Zstd::new()?);
            }
        }
        progress.encoded += data.len();
        if let Some(decoder) = &mut decoder {
            let start = Instant::now();
            let result = decoder.push(&data, &mut output, limit);
            progress.processing += start.elapsed();
            result?;
        } else {
            // 只限制未压缩正文的扩容幅度，不按声明长度提前分配或拒绝实际收到的数据
            let capacity = upper
                .filter(|&n| n >= progress.encoded)
                .unwrap_or(usize::MAX);
            output.append(&data, capacity);
        }
    }
    if decoder.is_some_and(|decoder| !decoder.finished) {
        return Err(RequestDecodeError::MalformedJson);
    }
    Ok(Upload::Streamed(output))
}

struct Zstd {
    decoder: Decoder<'static>,
    finished: bool,
}

impl Zstd {
    fn new() -> Result<Self, RequestDecodeError> {
        let mut decoder = Decoder::new().map_err(|_| RequestDecodeError::MalformedJson)?;
        decoder
            .set_parameter(DParameter::WindowLogMax(MAX_ZSTD_WINDOW_LOG))
            .map_err(|_| RequestDecodeError::MalformedJson)?;
        Ok(Self {
            decoder,
            finished: false,
        })
    }

    fn push(
        &mut self,
        mut input: &[u8],
        output: &mut JsonBodyBuffer,
        limit: usize,
    ) -> Result<(), RequestDecodeError> {
        let mut chunk = [0u8; 8192];
        loop {
            // 窗口限制跨帧有效，所有帧共用展开上限，超限探测只占一个栈上字节
            let budget = limit - output.len();
            let size = chunk.len().min(budget.saturating_add(1));
            let status = self
                .decoder
                .run_on_buffers(input, &mut chunk[..size])
                .map_err(|_| RequestDecodeError::MalformedJson)?;
            if status.bytes_written > budget {
                return Err(RequestDecodeError::DecompressedBodyTooLarge { limit_bytes: limit });
            }
            output.append(&chunk[..status.bytes_written], limit);
            input = &input[status.bytes_read..];
            self.finished = status.remaining == 0;
            if input.is_empty() && (self.finished || status.bytes_written < size) {
                return Ok(());
            }
            if status.bytes_read == 0 && status.bytes_written == 0 {
                return Err(RequestDecodeError::MalformedJson);
            }
        }
    }
}
