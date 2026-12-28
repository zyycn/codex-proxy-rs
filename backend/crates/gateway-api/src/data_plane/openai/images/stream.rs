//! Images 以首个原生响应帧确定交付格式，提交和取消沿用执行会话

use std::collections::VecDeque;

use axum::body::Body;
use bytes::Bytes;
use futures::future::BoxFuture;
use gateway_core::engine::{
    execution::StartedExecution,
    middleware::{
        MiddlewareBody, MiddlewareError, MiddlewareFrame, MiddlewareFraming, MiddlewareResponse,
    },
};
use gateway_protocol::openai::OPENAI_PROTOCOL;

use super::super::endpoints::{buffered_endpoint_response, endpoint_http_response};
use crate::data_plane::{
    error::engine_error_response,
    middleware::{PendingExecution, StreamDelivery},
    with_model_request_id,
};
use crate::middleware::headers::encode_headers;

pub(in crate::data_plane::openai) async fn image_stream_response(
    started: StartedExecution,
) -> Result<MiddlewareResponse, MiddlewareError> {
    let mut body = ImageBody {
        execution: PendingExecution::new(started.session),
        delivery: StreamDelivery::Ready,
        pending: VecDeque::new(),
        json: false,
    };
    // 只等首帧，确保 HTTP 错误和忽略 stream 的上游仍可原样返回
    let first = match body.next_frame().await {
        Ok(Some(frame)) => frame,
        Ok(None) => return Err(MiddlewareError::InvalidState),
        Err(MiddlewareError::Engine(error)) => {
            let response =
                with_model_request_id(engine_error_response(&error), &started.request_id);
            return buffered_endpoint_response(
                response,
                MiddlewareFraming::RawBytes,
                false,
                body.execution,
            )
            .await;
        }
        Err(error) => return Err(error),
    };
    body.json = first.framing() == MiddlewareFraming::JsonDocument;
    body.pending.push_front(first);
    let session = body
        .execution
        .session_mut()
        .ok_or(MiddlewareError::InvalidState)?;
    let content_type = if body.json {
        "application/json"
    } else {
        "text/event-stream"
    };
    let response = endpoint_http_response(session, Body::empty(), content_type);
    let response = with_model_request_id(response, &started.request_id);
    Ok(MiddlewareResponse::new(
        OPENAI_PROTOCOL.to_owned(),
        response.status().as_u16(),
        encode_headers(response.headers()),
        Box::new(body),
    ))
}

struct ImageBody {
    execution: PendingExecution,
    delivery: StreamDelivery,
    pending: VecDeque<MiddlewareFrame>,
    json: bool,
}

impl MiddlewareBody for ImageBody {
    fn next_frame(&mut self) -> BoxFuture<'_, Result<Option<MiddlewareFrame>, MiddlewareError>> {
        Box::pin(async move {
            loop {
                if let Some(frame) = self.pending.pop_front() {
                    return Ok(Some(frame));
                }
                if self.json || self.execution.is_finalized() {
                    return Ok(None);
                }
                let session = self
                    .execution
                    .session_mut()
                    .ok_or(MiddlewareError::InvalidState)?;
                let Some(batch) = self.delivery.next_batch(session).await? else {
                    if !self.delivery.is_committed() || !session.is_finalized() {
                        return Err(MiddlewareError::InvalidState);
                    }
                    // 空终帧只确认交付结束，不能给 Images 添加 [DONE]
                    return Ok(Some(MiddlewareFrame::new(
                        Bytes::new(),
                        MiddlewareFraming::SseEvent,
                        true,
                    )));
                };
                for event in batch.into_provider_events() {
                    let Some(wire) = event.wire_event() else {
                        continue;
                    };
                    if wire.protocol() != OPENAI_PROTOCOL {
                        return Err(MiddlewareError::InvalidState);
                    }
                    let frame = if let Some(raw) = wire.raw_sse_frame() {
                        MiddlewareFrame::new(raw.clone(), MiddlewareFraming::SseEvent, false)
                    } else if let Some(raw) = wire.raw_json_body() {
                        MiddlewareFrame::new(raw.clone(), MiddlewareFraming::JsonDocument, true)
                    } else {
                        return Err(MiddlewareError::InvalidState);
                    };
                    self.pending
                        .push_back(frame.with_transformed(event.middleware_transformed()));
                }
            }
        })
    }

    fn commit_downstream(
        &mut self,
        status: Option<u16>,
    ) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        Box::pin(async move {
            let session = self
                .execution
                .session_mut()
                .ok_or(MiddlewareError::InvalidState)?;
            if self
                .delivery
                .commit_downstream(Some(session), status)
                .await?
                && self.json
            {
                // 单文档交付不会再轮询正文，在此消费其余结算事实并确认 EOF
                while let Some(batch) = session.next_event().await? {
                    if batch
                        .into_provider_events()
                        .iter()
                        .any(|event| event.wire_event().is_some())
                    {
                        return Err(MiddlewareError::InvalidState);
                    }
                }
                if !session.is_finalized() {
                    return Err(MiddlewareError::InvalidState);
                }
            }
            Ok(())
        })
    }

    fn record_client_status(&mut self, status: u16) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        Box::pin(async move {
            if let Some(session) = self.execution.session_mut() {
                session.record_client_status(status).await?;
            }
            Ok(())
        })
    }

    fn is_finalized(&self) -> bool {
        self.execution.is_finalized()
    }

    fn close(mut self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move { self.execution.cancel_and_finalize().await })
    }
}
