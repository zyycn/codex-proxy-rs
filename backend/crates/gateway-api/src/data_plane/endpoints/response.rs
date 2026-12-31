//! 插件 HTTP 原始响应的单次提交、增量交付和提前取消

use axum::{
    body::{Body, Bytes},
    http::{HeaderName, HeaderValue, StatusCode, header},
    response::Response,
};
use gateway_core::{
    engine::{CoordinatedEvent, middleware::MiddlewareError},
    event::ProviderResponseHeader,
};

use crate::data_plane::{
    error::engine_error_response,
    headers::response_connection_options,
    middleware::{PendingExecution, StreamDelivery},
    provider_endpoints::invalid_upstream_response,
};

pub(super) async fn stream(mut pending: PendingExecution, head_only: bool) -> Response {
    let mut delivery = StreamDelivery::Ready;
    let (mut response, chunks) = match first(&mut pending, &mut delivery).await {
        Ok(first) => first,
        Err(error) => {
            let response = match error {
                MiddlewareError::Engine(error) => engine_error_response(&error),
                _ => invalid_upstream_response(),
            };
            let response = pending.record_response_status(response).await;
            pending.cancel_and_finalize().await;
            return response;
        }
    };
    let stream = body_stream(pending, delivery, chunks);
    if head_only
        || matches!(
            response.status(),
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
        )
    {
        // HTTP 栈不会轮询无正文的响应，仍需驱动插件终态和用量结算
        use futures::StreamExt as _;
        let mut stream = std::pin::pin!(stream);
        while let Some(next) = stream.next().await {
            if next.is_err() {
                return invalid_upstream_response();
            }
        }
    } else {
        *response.body_mut() = Body::from_stream(stream);
    }
    response
}

fn body_stream(
    mut pending: PendingExecution,
    mut delivery: StreamDelivery,
    chunks: Vec<Bytes>,
) -> impl futures::Stream<Item = Result<Bytes, MiddlewareError>> {
    async_stream::try_stream! {
        for bytes in chunks {
            yield bytes;
        }
        while let Some(batch) = delivery.next_batch(pending.session_mut().ok_or(MiddlewareError::InvalidState)?).await? {
            for bytes in decode(batch, None)? {
                yield bytes;
            }
        }
        if !pending.is_finalized() {
            Err(MiddlewareError::InvalidState)?;
        }
        pending.disarm();
    }
}

async fn first(
    pending: &mut PendingExecution,
    delivery: &mut StreamDelivery,
) -> Result<(Response, Vec<Bytes>), MiddlewareError> {
    let batch = delivery
        .next_batch(pending.session_mut().ok_or(MiddlewareError::InvalidState)?)
        .await?
        .ok_or(MiddlewareError::InvalidState)?;
    let mut response = Response::new(Body::empty());
    let bytes = decode(batch, Some(&mut response))?;
    delivery
        .commit_downstream(pending.session_mut(), Some(response.status().as_u16()))
        .await?;
    Ok((response, bytes))
}

fn decode(
    batch: CoordinatedEvent,
    mut head: Option<&mut Response>,
) -> Result<Vec<Bytes>, MiddlewareError> {
    let mut chunks = Vec::new();
    for event in batch.into_provider_events() {
        if let Some((status, headers)) = event.endpoint_head() {
            let response = head.take().ok_or(MiddlewareError::InvalidState)?;
            set_head(response, status, headers)?;
        }
        if let (_, Some(wire)) = event.into_parts() {
            if wire.protocol() != super::PROTOCOL {
                return Err(MiddlewareError::InvalidState);
            }
            head = None;
            let bytes = wire
                .into_raw_http_body()
                .ok_or(MiddlewareError::InvalidState)?;
            if !bytes.is_empty() {
                chunks.push(bytes);
            }
        }
    }
    Ok(chunks)
}

fn set_head(
    response: &mut Response,
    status: u16,
    headers: &[ProviderResponseHeader],
) -> Result<(), MiddlewareError> {
    if !(200..=599).contains(&status) {
        return Err(MiddlewareError::InvalidState);
    }
    *response.status_mut() =
        StatusCode::from_u16(status).map_err(|_| MiddlewareError::InvalidState)?;
    let options = response_connection_options(headers);
    for field in headers {
        let name = HeaderName::from_bytes(field.name().as_bytes())
            .map_err(|_| MiddlewareError::InvalidState)?;
        // 原始正文未经转码，保留实体类型和编码，逐跳头及长度由 HTTP 栈管理
        if matches!(name, header::CONTENT_TYPE | header::CONTENT_ENCODING) {
            if options.iter().any(|option| option == name.as_str()) {
                continue;
            }
        } else if !gateway_protocol::http::response_header_is_forwardable(name.as_str(), &options) {
            continue;
        }
        let value = HeaderValue::from_maybe_shared(field.value().clone())
            .map_err(|_| MiddlewareError::InvalidState)?;
        response.headers_mut().append(name, value);
    }
    Ok(())
}
