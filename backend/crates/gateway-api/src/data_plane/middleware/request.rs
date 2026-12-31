//! 请求身份冻结、单次 next 与调用代次保活；HTTP 编码在 http 子模块中完成

use crate::middleware::headers::{decode_headers, encode_headers};

use crate::data_plane::error::gateway_error_response;
use axum::{http::HeaderMap, response::Response};
use bytes::Bytes;
use futures::future::BoxFuture;
use gateway_core::{
    engine::{
        execution::{
            AuthenticatedClient, ClientTransport, ExecutionService, PreparedRootExecution,
        },
        middleware::{
            FrozenMiddlewarePlan, MiddlewareBody, MiddlewareError, MiddlewareFrame,
            MiddlewareHeader, MiddlewareMount, MiddlewareRequest, MiddlewareResponse,
            MiddlewareTarget,
        },
    },
    lifecycle::CancellationToken,
    operation::OperationKind,
};
use gateway_protocol::openai::OPENAI_PROTOCOL;
use std::{future::Future, sync::Arc};

use super::http::{ExpectedBody, buffered_response, error_response, into_http_response};

pub(crate) struct RequestInput {
    pub endpoint: String,
    pub protocol: String,
    pub operation: Option<OperationKind>,
    pub transport: ClientTransport,
    pub model_hint: Option<String>,
    pub headers: Vec<MiddlewareHeader>,
    pub body: Bytes,
}

impl RequestInput {
    pub(crate) fn query(endpoint: String, model_hint: Option<String>, headers: &HeaderMap) -> Self {
        Self {
            endpoint,
            protocol: OPENAI_PROTOCOL.to_owned(),
            operation: None,
            transport: ClientTransport::HttpJson,
            model_hint,
            headers: encode_headers(headers),
            body: Bytes::new(),
        }
    }
}

/// 已鉴权只读查询共用入口；不重新鉴权、计量或创建 Provider attempt
pub(crate) async fn query_response<F, Fut>(
    execution: Arc<dyn ExecutionService>,
    client: AuthenticatedClient,
    input: RequestInput,
    terminal: F,
) -> Response
where
    F: FnOnce(AuthenticatedClient) -> Fut + Send + 'static,
    Fut: Future<Output = Response> + Send + 'static,
{
    let prepared = match execution.prepare_verified_execution(client) {
        Ok(prepared) => prepared,
        Err(error) => return gateway_error_response(&error),
    };
    let protocol = input.protocol.clone();
    let expected_protocol = protocol.clone();
    let result = invoke_request(
        execution,
        prepared,
        input,
        Box::new(move |prepared, request| {
            Box::pin(async move {
                if request.protocol() != protocol || !request.body().is_empty() {
                    return Err(MiddlewareError::Rejected);
                }
                buffered_response(&protocol, terminal(prepared.client().clone()).await).await
            })
        }),
    )
    .await;
    match result {
        Ok(response) => {
            into_http_response(response, ExpectedBody::SingleJson, &expected_protocol).await
        }
        Err(error) => error_response(error),
    }
}

pub(crate) type RequestTerminal = Box<
    dyn FnOnce(
            PreparedRootExecution,
            MiddlewareRequest,
        ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>>
        + Send,
>;

pub(crate) async fn invoke_request(
    execution: Arc<dyn ExecutionService>,
    prepared: PreparedRootExecution,
    input: RequestInput,
    terminal: RequestTerminal,
) -> Result<MiddlewareResponse, MiddlewareError> {
    RequestInvocation::new(execution.as_ref(), prepared)
        .invoke(input, terminal)
        .await
}

pub(in crate::data_plane) struct RequestInvocation {
    prepared: PreparedRootExecution,
    lifetime: RequestLifetime,
}

impl RequestInvocation {
    pub(in crate::data_plane) fn new(
        execution: &dyn ExecutionService,
        mut prepared: PreparedRootExecution,
    ) -> Self {
        let origin = crate::middleware::current();
        if let Some(origin) = &origin {
            prepared = prepared.with_extension_scope(origin.extensions.clone());
        }
        let lifetime = RequestLifetime {
            cancellation: prepared.cancellation(),
            plan: origin
                .and_then(|origin| origin.plan)
                .or_else(|| execution.middleware_plan(&prepared)),
        };
        Self { prepared, lifetime }
    }

    /// 即使没有匹配 Request 挂载，冻结计划仍可能改写 Attempt 事件
    pub(in crate::data_plane) fn has_request_or_attempt(&self) -> bool {
        self.lifetime
            .plan
            .as_ref()
            .is_some_and(FrozenMiddlewarePlan::has_request_or_attempt)
    }

    pub(in crate::data_plane) async fn invoke(
        self,
        input: RequestInput,
        terminal: RequestTerminal,
    ) -> Result<MiddlewareResponse, MiddlewareError> {
        let Self {
            mut prepared,
            lifetime,
        } = self;
        let matched = lifetime.plan.as_ref().and_then(|plan| {
            let context = prepared.middleware_context(
                MiddlewareTarget {
                    request_id: prepared.request_id().clone(),
                    mount: MiddlewareMount::Request,
                    attempt_index: None,
                    operation: input.operation,
                    endpoint: input.endpoint,
                    transport: input.transport,
                    provider: None,
                    model: input.model_hint,
                    account_id: None,
                },
                prepared.extension_scope(),
            );
            plan.matches_request(&context).then_some((plan, context))
        });
        let request = MiddlewareRequest::new(input.protocol, input.headers, input.body);
        let response = if let Some((plan, context)) = matched {
            let request = request.with_settings(prepared.request_settings());
            let next =
                gateway_core::middleware::compose(Vec::new(), move |request: MiddlewareRequest| {
                    Box::pin(async move {
                        if let Some(settings) = request.settings() {
                            prepared
                                .apply_settings(settings)
                                .map_err(MiddlewareError::Gateway)?;
                        }
                        terminal(prepared, request).await
                    })
                });
            plan.handle(context, request, next).await?
        } else {
            terminal(prepared, request).await?
        };
        Ok(wrap_response_body(response, |body| {
            Box::new(RequestBody { body, lifetime })
        }))
    }
}

/// 包装惰性正文时保留响应头和宿主来源事实，执行守卫随原正文转交
pub(in crate::data_plane) fn wrap_response_body(
    response: MiddlewareResponse,
    wrap: impl FnOnce(Box<dyn MiddlewareBody>) -> Box<dyn MiddlewareBody>,
) -> MiddlewareResponse {
    let (protocol, status, headers, body, envelope) = response.into_parts();
    let mut response = MiddlewareResponse::new(protocol, status, headers, wrap(body));
    if let Some(envelope) = envelope {
        response = response.with_envelope(envelope);
    }
    response
}

struct RequestLifetime {
    cancellation: CancellationToken,
    plan: Option<FrozenMiddlewarePlan>,
}

impl Drop for RequestLifetime {
    fn drop(&mut self) {
        // 包括还在 next 中等待、客户端断开和提前关流；不启动第二份账本终结逻辑
        self.cancellation.cancel();
    }
}

struct RequestBody {
    body: Box<dyn MiddlewareBody>,
    lifetime: RequestLifetime,
}

impl MiddlewareBody for RequestBody {
    fn next_frame(&mut self) -> BoxFuture<'_, Result<Option<MiddlewareFrame>, MiddlewareError>> {
        self.body.next_frame()
    }

    fn commit_downstream(
        &mut self,
        status: Option<u16>,
    ) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        self.body.commit_downstream(status)
    }

    fn record_client_status(&mut self, status: u16) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        self.body.record_client_status(status)
    }

    fn is_finalized(&self) -> bool {
        self.body.is_finalized()
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let Self { body, lifetime } = *self;
            body.close().await;
            drop(lifetime);
        })
    }
}

/// 终点重新解码插件改写的请求；冻结认证身份不从这些 header 再次取得
pub(crate) fn request_parts(
    request: MiddlewareRequest,
) -> Result<(String, HeaderMap, Bytes), MiddlewareError> {
    let (protocol, headers, body) = request.into_parts();
    Ok((protocol, decode_headers(headers)?, body))
}
