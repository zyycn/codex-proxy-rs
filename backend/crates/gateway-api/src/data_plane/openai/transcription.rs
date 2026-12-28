//! OpenAI 听写入口，按本次请求的大小上限转发原始表单

use std::net::SocketAddr;

use axum::{
    body::{Body, BodyDataStream, Bytes, HttpBody},
    extract::{ConnectInfo, DefaultBodyLimit, Extension, FromRequest, Request, State},
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
};
use futures::StreamExt;
use gateway_core::{
    account::GroupFeature,
    engine::{
        execution::{ClientTransport, ExecutionService, PreparedRootExecution},
        middleware::{MiddlewareMount, MiddlewareTarget},
    },
    error::{GatewayError, GatewayErrorKind},
    operation::{
        HttpUploadError, Operation, OperationKind, ProviderHttpHeader, ProviderHttpMethod,
        ProviderHttpRequest, RawHttpPayload,
    },
};
use gateway_protocol::openai::OPENAI_PROTOCOL;

use super::{
    TRANSCRIPTIONS_PATH, authenticate_openai_client, endpoints::prepared_endpoint_response,
};
use crate::{
    ApiState,
    data_plane::{
        auth::client_access_error_response, error::gateway_error_response,
        headers::session_context, middleware::RequestInput,
    },
    middleware::headers::encode_headers,
    request_context::request_client_context,
};

pub(super) async fn transcribe(
    State(state): State<ApiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    mut request: Request,
) -> Response {
    let service = state.data_plane();
    let headers = request.headers();
    let client = match authenticate_openai_client(service, headers).await {
        Ok(client) => client,
        Err(error) => return client_access_error_response(error),
    };
    let execution = service.execution();
    let prepared = match execution.prepare_execution(client).await {
        Ok(prepared) => prepared,
        Err(error) => return gateway_error_response(&error),
    };
    // 上传前拒绝完全禁用的 Key，混合分组仍由 Provider 在选号时收窄
    let feature = GroupFeature::Transcription;
    if !prepared
        .client()
        .policy()
        .account_scope()
        .permissions()
        .allows(feature)
    {
        return gateway_error_response(&GatewayError::from(
            gateway_core::error::DeniedGroupFeature::from(feature),
        ));
    }
    let limit = prepared
        .client()
        .snapshot()
        .responses_max_decompressed_body_bytes();
    if headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|len| len > limit as u64)
    {
        return gateway_error_response(&upload_error(HttpUploadError::TooLarge));
    }
    let (client_ip, user_agent) = request_client_context(
        headers,
        connect_info.map(|Extension(ConnectInfo(address))| address),
    );
    let headers = encode_headers(headers);
    let buffer = match needs_buffer(execution.as_ref(), &prepared) {
        Ok(buffer) => buffer,
        Err(error) => return gateway_error_response(&error),
    };
    let (body, stream) = if buffer {
        DefaultBodyLimit::max(limit).apply(&mut request);
        match Bytes::from_request(request, &()).await {
            Ok(body) => (body, None),
            Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                return gateway_error_response(&upload_error(HttpUploadError::TooLarge));
            }
            Err(error) => return error.into_response(),
        }
    } else {
        (Bytes::new(), Some(request.into_body()))
    };
    prepared_endpoint_response(
        service.clone(),
        prepared,
        RequestInput {
            endpoint: TRANSCRIPTIONS_PATH.to_owned(),
            protocol: OPENAI_PROTOCOL.to_owned(),
            operation: Some(OperationKind::ProviderHttp),
            transport: ClientTransport::HttpJson,
            model_hint: None,
            headers,
            body,
        },
        client_ip,
        user_agent,
        move |body, headers| async move {
            decode(stream.unwrap_or_else(|| Body::from(body)), headers, limit).await
        },
    )
    .await
}

// 任一阶段需要完整正文时，在读取请求前统一选择有界缓冲
fn needs_buffer(
    execution: &dyn ExecutionService,
    prepared: &PreparedRootExecution,
) -> Result<bool, GatewayError> {
    let origin = crate::middleware::current();
    let scope = origin
        .as_ref()
        .map_or_else(|| prepared.extension_scope(), |o| o.extensions.clone());
    let plan = execution.middleware_plan(prepared);
    let request_plan = origin
        .as_ref()
        .and_then(|o| o.plan.as_ref())
        .or(plan.as_ref());
    let context = |mount, provider| {
        prepared.middleware_context(
            MiddlewareTarget {
                request_id: prepared.request_id().clone(),
                mount,
                attempt_index: None,
                operation: (mount != MiddlewareMount::Outbound)
                    .then_some(OperationKind::ProviderHttp),
                endpoint: TRANSCRIPTIONS_PATH.to_owned(),
                transport: ClientTransport::HttpJson,
                provider,
                model: None,
                account_id: None,
            },
            scope.clone(),
        )
    };
    if request_plan.is_some_and(|p| p.matches_request(&context(MiddlewareMount::Request, None))) {
        return Ok(true);
    }
    if let Some(plan) = plan {
        let provider = super::provider_kind()?;
        if plan.matches_request(&context(MiddlewareMount::Attempt, Some(provider.clone())))
            || plan.has_outbound(&context(MiddlewareMount::Outbound, Some(provider)))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn invalid(message: &'static str) -> GatewayError {
    GatewayError::new(GatewayErrorKind::InvalidRequest, message)
}

fn upload_error(error: HttpUploadError) -> GatewayError {
    match error {
        HttpUploadError::Invalid(message) => invalid(message),
        HttpUploadError::TooLarge => {
            invalid("Transcription request is too large.").with_client_code("request_too_large")
        }
    }
}

async fn next_chunk(
    body: &mut BodyDataStream,
    remaining: &mut usize,
) -> Result<Option<Bytes>, HttpUploadError> {
    while let Some(frame) = body.next().await {
        let chunk =
            frame.map_err(|_| HttpUploadError::Invalid("Failed to read transcription upload."))?;
        if !chunk.is_empty() {
            *remaining = remaining
                .checked_sub(chunk.len())
                .ok_or(HttpUploadError::TooLarge)?;
            return Ok(Some(chunk));
        }
    }
    Ok(None)
}

async fn decode(
    body: Body,
    headers: HeaderMap,
    mut limit: usize,
) -> Result<Operation, GatewayError> {
    let mut types = headers.get_all(CONTENT_TYPE).iter();
    let content_type = types
        .next()
        .filter(|_| types.next().is_none())
        .and_then(|value| value.to_str().ok())
        .filter(|value| multer::parse_boundary(value).is_ok_and(|b| !b.is_empty()))
        .ok_or_else(|| invalid("Transcription requires multipart/form-data with a boundary."))?;

    // 只校验传输边界，不读取或重写表单字段
    // 分块请求按实际读取量扣减预算
    let mut body = body.into_data_stream();
    let first = next_chunk(&mut body, &mut limit)
        .await
        .map_err(upload_error)?
        .ok_or_else(|| invalid("Transcription requires a request body."))?;
    let mut payload = RawHttpPayload::new(OPENAI_PROTOCOL, first)
        .map_err(|_| invalid("Invalid transcription body."))?
        .with_context(session_context(&headers));
    if !body.is_end_stream() {
        payload = payload.with_upload(Box::pin(async_stream::try_stream! {
            while let Some(chunk) = next_chunk(&mut body, &mut limit).await? {
                yield chunk;
            }
        }));
    }
    let request = ProviderHttpRequest::new(
        "transcribe",
        ProviderHttpMethod::Post,
        None,
        vec![ProviderHttpHeader::new(
            CONTENT_TYPE.as_str(),
            Bytes::copy_from_slice(content_type.as_bytes()),
        )],
        payload,
    )
    .map_err(|_| invalid("Invalid transcription request."))?;
    Ok(Operation::ProviderHttp(request))
}
