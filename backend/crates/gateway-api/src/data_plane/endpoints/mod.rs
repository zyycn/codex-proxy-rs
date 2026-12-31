//! 从固定路由未匹配的请求进入插件端点，鉴权后按同一快照解析目标和启动执行

mod request;
mod response;
mod websocket;

use std::net::SocketAddr;

use axum::{
    body::Bytes,
    extract::{ConnectInfo, FromRequestParts, Request, WebSocketUpgrade},
    http::{Method, header},
    response::{IntoResponse, Response},
};
use gateway_core::{
    engine::execution::{ClientTransport, ExecutionRequestMetadata},
    error::{GatewayError, GatewayErrorKind},
    operation::{Operation, ProviderHttpHeader, ProviderHttpRequest, RawHttpPayload},
};

use super::{
    auth::{authenticate_bearer_client, client_access_error_response},
    error::{gateway_error_response, runtime_unavailable_response},
    headers::raw_request_headers,
    middleware::PendingExecution,
    service::DataPlaneService,
    with_model_request_id,
};
use crate::request_context::request_client_context;

const PROTOCOL: &str = "provider-http";

pub(super) fn is_websocket(request: &Request) -> bool {
    request
        .headers()
        .get(header::UPGRADE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
}

pub(super) async fn serve(
    service: &DataPlaneService,
    request: Request,
    websocket: bool,
) -> Result<Response, Response> {
    let (mut parts, body) = request.into_parts();
    let client = authenticate_bearer_client(service, &parts.headers)
        .await
        .map_err(client_access_error_response)?;
    let execution = service.execution();
    let prepared = execution
        .prepare_execution(client)
        .await
        .map_err(|error| gateway_error_response(&error))?;
    let snapshot = prepared.client().snapshot();
    let method = parts.method.as_str();
    let path = parts.uri.path();
    let needs_model = snapshot
        .endpoints()
        .is_some_and(|registry| registry.requires_model(method, path, websocket));
    let (model, upload) = if websocket {
        let model = if needs_model {
            Some(request::websocket_model(&parts.uri).ok_or_else(request::invalid_model_query)?)
        } else {
            None
        };
        (model, None)
    } else {
        request::read(
            body,
            &parts.headers,
            snapshot.responses_max_decompressed_body_bytes(),
            needs_model,
        )
        .await?
    };
    let matched = snapshot
        .resolve_endpoint(method, path, websocket, model.as_deref())
        .map_err(|_| {
            gateway_error_response(&GatewayError::new(
                GatewayErrorKind::ModelNotFound,
                "Requested provider endpoint or model was not found.",
            ))
        })?;
    let mut payload = RawHttpPayload::new(PROTOCOL, Bytes::new()).map_err(|_| invalid_request())?;
    let upgrade = if websocket {
        let ws = WebSocketUpgrade::from_request_parts(&mut parts, &())
            .await
            .map_err(IntoResponse::into_response)?;
        let (stream, input) = websocket::upload(service, &parts.extensions)
            .map_err(|_| runtime_unavailable_response().into_response())?;
        payload = payload.with_upload(stream);
        Some((ws, input))
    } else {
        if let Some(stream) = upload {
            payload = payload.with_upload(stream);
        }
        None
    };

    let (client_ip, user_agent) = request_client_context(
        &parts.headers,
        parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0),
    );
    let headers = raw_request_headers(&parts.headers)
        .map(|(name, value)| {
            ProviderHttpHeader::new(name.as_str(), Bytes::copy_from_slice(value.as_bytes()))
        })
        .collect();
    let endpoint = matched.endpoint.path.clone();
    let provider = matched.provider.clone();
    let upstream_model = matched.upstream_model.clone();
    let request = ProviderHttpRequest::for_endpoint(
        matched,
        parts.uri.query().map(str::to_owned),
        headers,
        payload,
    )
    .map_err(|_| invalid_request())?;
    let started = execution
        .start_prepared_provider_endpoint(
            prepared,
            provider,
            upstream_model,
            Operation::ProviderHttp(request),
            ExecutionRequestMetadata {
                protocol: PROTOCOL.to_owned(),
                endpoint,
                transport: if websocket {
                    ClientTransport::WebSocket
                } else {
                    ClientTransport::HttpJson
                },
                stream: true,
                client_ip,
                user_agent,
                previous_response_id: None,
            },
        )
        .await
        .map_err(|error| gateway_error_response(&error))?;
    let pending = PendingExecution::new(started.session);
    let response = match upgrade {
        Some((ws, input)) => websocket::upgrade(ws, input, pending),
        None => response::stream(pending, parts.method == Method::HEAD).await,
    };
    Ok(with_model_request_id(response, &started.request_id))
}

fn invalid_request() -> Response {
    gateway_error_response(&GatewayError::new(
        GatewayErrorKind::InvalidRequest,
        "Provider HTTP request is invalid.",
    ))
}
