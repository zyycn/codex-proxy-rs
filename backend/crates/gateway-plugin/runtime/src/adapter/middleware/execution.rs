//! 选择挂载边界并用 Core 续体组合中间件链

use super::{MiddlewareEntry, PluginMiddlewarePlan};
use futures::future::BoxFuture;
use gateway_core::engine::extensions::ExtensionCallScope;
use gateway_core::engine::middleware::{
    MiddlewareContext, MiddlewareError, MiddlewareMount, MiddlewareNext, MiddlewarePlan,
    MiddlewareRequest, MiddlewareResponse,
};
use gateway_core::middleware::{Middleware, Next};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::routing::{AccountGroupId, ProviderKind};
use std::sync::Arc;

// 协议适配只提供选择条件与单层调用；顺序、上下文捕获和续体拼接共用这一个入口
type Invoke<Context, Input, Output, Error> = fn(
    Arc<MiddlewareEntry>,
    Context,
    Input,
    Next<Input, Output, Error>,
) -> BoxFuture<'static, Result<Output, Error>>;

impl PluginMiddlewarePlan {
    fn has_matching_entry(&self, mount: MiddlewareMount, context: &MiddlewareContext) -> bool {
        self.middleware
            .get(&mount)
            .is_some_and(|entries| entries.iter().any(|entry| matches_context(entry, context)))
    }

    fn chain<Context, Input, Output, Error>(
        &self,
        mount: MiddlewareMount,
        context: Context,
        select: impl Fn(&MiddlewareEntry, &Context) -> bool,
        invoke: Invoke<Context, Input, Output, Error>,
        next: Next<Input, Output, Error>,
    ) -> Next<Input, Output, Error>
    where
        Context: Clone + Send + 'static,
        Input: Send + 'static,
        Output: Send + 'static,
        Error: Send + 'static,
    {
        let Some(entries) = self.middleware.get(&mount) else {
            return next;
        };
        let layers = entries
            .iter()
            .filter(|entry| select(entry, &context))
            .map(|entry| -> Middleware<Input, Output, Error> {
                let entry = Arc::clone(entry);
                let context = context.clone();
                Box::new(move |input, next| invoke(entry, context, input, next))
            })
            .collect::<Vec<_>>();
        if layers.is_empty() {
            return next;
        }
        gateway_core::middleware::compose(layers, move |input| next.run(input))
    }
}

impl MiddlewarePlan for PluginMiddlewarePlan {
    fn preserves_model_bindings(
        &self,
        route: gateway_core::engine::ModelRouteScope<'_>,
        provider: &gateway_core::routing::ProviderKind,
        target: &gateway_core::routing::UpstreamModelId,
    ) -> bool {
        [MiddlewareMount::Attempt, MiddlewareMount::Outbound]
            .iter()
            .filter_map(|mount| self.middleware.get(mount))
            .flatten()
            .all(|entry| {
                let matches = |model| {
                    entry.matches_processing(
                        route.extensions,
                        route.client_api_key,
                        route.account_groups,
                        Some(provider),
                        Some(model),
                    )
                };
                !matches(route.model) || matches(target.as_str())
            })
    }

    fn allows_replayable_prelude(&self) -> bool {
        // 只有请求层能在直接交还原正文与插件接管流之间作出明确区分
        self.middleware.len() == 1 && self.middleware.contains_key(&MiddlewareMount::Request)
    }

    fn has_request_or_attempt(&self) -> bool {
        self.middleware.contains_key(&MiddlewareMount::Request)
            || self.middleware.contains_key(&MiddlewareMount::Attempt)
    }

    fn matches_request(&self, context: &MiddlewareContext) -> bool {
        self.has_matching_entry(context.mount(), context)
    }

    fn has_outbound(&self, context: &MiddlewareContext) -> bool {
        self.has_matching_entry(MiddlewareMount::Outbound, context)
    }

    fn handle_outbound(
        &self,
        context: MiddlewareContext,
        request: gateway_core::engine::middleware::outbound::Request,
        next: gateway_core::engine::middleware::outbound::Next,
    ) -> BoxFuture<
        'static,
        Result<gateway_core::engine::middleware::outbound::Request, MiddlewareError>,
    > {
        self.chain(
            MiddlewareMount::Outbound,
            context,
            matches_context,
            |entry, context, request, next| {
                Box::pin(super::outbound::invoke(entry, context, request, next))
            },
            next,
        )
        .run(request)
    }

    fn has_service(&self) -> bool {
        self.middleware.contains_key(&MiddlewareMount::Service)
    }
    fn handle_service(
        &self,
        context: gateway_core::engine::middleware::service::Context,
        input: gateway_core::engine::middleware::service::Value,
        next: gateway_core::engine::middleware::service::Next,
    ) -> BoxFuture<
        'static,
        Result<
            gateway_core::engine::middleware::service::Value,
            gateway_core::engine::middleware::service::Error,
        >,
    > {
        self.chain(
            MiddlewareMount::Service,
            context,
            |entry, context| !context.extensions.contains(&entry.instance_id),
            |entry, context, input, next| {
                Box::pin(super::service::invoke(entry, context, input, next))
            },
            next,
        )
        .run(input)
    }

    fn has_websocket(&self) -> bool {
        self.middleware.contains_key(&MiddlewareMount::WebSocket)
    }
    fn matches_websocket(&self, error_code: Option<&str>) -> bool {
        self.middleware
            .get(&MiddlewareMount::WebSocket)
            .is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.matches_websocket(error_code))
            })
    }
    fn handle_websocket(
        &self,
        context: gateway_core::engine::middleware::websocket::Context,
        message: gateway_core::engine::middleware::websocket::Message,
        next: gateway_core::engine::middleware::websocket::Next,
    ) -> BoxFuture<
        'static,
        Result<Option<gateway_core::engine::middleware::websocket::Message>, MiddlewareError>,
    > {
        self.chain(
            MiddlewareMount::WebSocket,
            context,
            |entry, context| entry.matches_websocket(context.error_code.as_deref()),
            |entry, context, message, next| {
                Box::pin(super::websocket::invoke(entry, context, message, next))
            },
            next,
        )
        .run(message)
    }
    fn has_http(&self) -> bool {
        self.middleware.contains_key(&MiddlewareMount::Http)
    }

    fn handle_http(
        &self,
        context: gateway_core::engine::middleware::http::Context,
        request: gateway_core::engine::middleware::http::Request,
        next: gateway_core::engine::middleware::http::Next,
    ) -> BoxFuture<'static, Result<gateway_core::engine::middleware::http::Response, MiddlewareError>>
    {
        // 每次分派按进入中间件链时的路径选定实例，链内改写只影响后续处理和路由
        let path = request.uri().path();
        self.chain(
            MiddlewareMount::Http,
            context,
            |entry, context| {
                !context.extensions.contains(&entry.instance_id) && entry.matches_http(path)
            },
            |entry, context, request, next| {
                Box::pin(super::http::invoke(entry, context, request, next))
            },
            next,
        )
        .run(request)
    }

    fn handle(
        &self,
        context: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        self.chain(
            context.mount(),
            context,
            matches_context,
            |entry, context, request, next| {
                Box::pin(super::request::invoke(entry, context, request, next))
            },
            next,
        )
        .run(request)
    }
}

impl MiddlewareEntry {
    fn matches_http(&self, path: &str) -> bool {
        self.http_paths.is_empty() || self.http_paths.iter().any(|pattern| pattern.matches(path))
    }

    fn matches_websocket(&self, error_code: Option<&str>) -> bool {
        self.websocket_error_codes.is_empty()
            || error_code.is_some_and(|code| self.websocket_error_codes.contains(code))
    }

    fn matches_processing(
        &self,
        extensions: &ExtensionCallScope,
        key: &ClientApiKeyId,
        groups: &[AccountGroupId],
        provider: Option<&ProviderKind>,
        model: Option<&str>,
    ) -> bool {
        !extensions.contains(&self.instance_id)
            && self.scope.matches_processing(key, groups, provider, model)
    }
}

fn matches_context(entry: &MiddlewareEntry, context: &MiddlewareContext) -> bool {
    entry.matches_processing(
        context.extension_scope(),
        context.client_key_id(),
        context.account_group_ids(),
        context.provider(),
        context.model(),
    )
}
