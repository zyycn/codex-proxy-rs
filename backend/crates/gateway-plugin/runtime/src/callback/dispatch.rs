//! 将有效父调用的宿主回调分派到所属原生能力，并随调用撤销资源

use std::sync::{Arc, Weak};

use futures::future::BoxFuture;
use gateway_plugin_sdk::{
    CallContext, ErrorCode, PluginFault,
    call::{host, middleware as middleware_wire, provider::ENDPOINT_READ, services},
    client::CallDeadline,
};

use super::{CallResources, CallbackScope, PluginCallbacks, denied, http, upstream};
use crate::{CallbackHandler, RpcReply};

// 每个领域在处理器旁声明自己接收的回调，新增方法由穷尽匹配约束
macro_rules! methods {
    ($($variant:ident => $name:path),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub(in crate::callback) enum Method {
            $($variant),+
        }

        impl Method {
            pub(in crate::callback) fn parse(method: &str) -> Option<Self> {
                match method {
                    $($name => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}
pub(super) use methods;

impl CallbackHandler for PluginCallbacks {
    fn begin(&self, context: &CallContext, deadline: &CallDeadline) {
        let scope = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&context.resource_scope_id)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let mut scope = CallbackScope::for_call(context);
                if context.stage == gateway_plugin_sdk::Stage::Registration {
                    scope.request_body_limit = self.registration_body_limit;
                }
                Arc::new(scope)
            });
        let middleware = self
            .pending_middleware
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&context.resource_scope_id);
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                context.call_id,
                Arc::new(CallResources::new(context, deadline, scope, middleware)),
            );
    }

    fn finish(&self, context: &CallContext) {
        let call = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&context.call_id);
        if let Some(call) = call {
            call.close();
        }
    }

    fn call(
        &self,
        context: CallContext,
        method: String,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'_, Result<RpcReply, PluginFault>> {
        let call = self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&context.call_id)
            .cloned();
        Box::pin(async move {
            let call = call.ok_or_else(denied)?;
            let scope = &call.scope;
            if !scope.authorizes(&context) {
                return Err(denied());
            }
            if method == host::LOG {
                // 日志在预留写入槽位时复核父调用，记录本身不改变受管 HTTP 的重放判断
                return self.log.record(&call, context, params, &payload);
            }
            let upstream = upstream::Method::parse(&method);
            let middleware = {
                let state = call.active_state()?;
                if let Some(managed) = &scope.upstream
                    && !upstream.is_some_and(upstream::Method::is_http)
                {
                    managed.replay.invalidate();
                }
                if matches!(
                    method.as_str(),
                    middleware_wire::NEXT_METHOD
                        | middleware_wire::BODY_READ_METHOD
                        | middleware_wire::BODY_FACTS_METHOD
                        | middleware_wire::BODY_CLOSE_METHOD
                        | middleware_wire::http::UPGRADE_METHOD
                        | middleware_wire::http::RECEIVE_METHOD
                        | middleware_wire::websocket::SEND_METHOD
                ) {
                    Some(state.middleware.clone().ok_or_else(denied)?)
                } else {
                    None
                }
            };
            if let Some(middleware) = middleware {
                return middleware.invoke(method, params, payload).await;
            }
            if method == ENDPOINT_READ {
                return super::endpoint::read(&call, params, &payload).await;
            }
            if let Some(operation) = super::provider::Method::parse(&method) {
                return self
                    .provider_call(&context, operation, params, &payload)
                    .await;
            }
            if let Some(operation) = http::Internal::parse(&method) {
                return tokio::select! {
                    biased;
                    () = call.cancellation.cancelled() => Err(PluginFault::new(ErrorCode::Cancelled, "HTTP callback cancelled")),
                    result = operation.call(&self.services, &context, &call, params, payload) => result,
                };
            }
            if method == services::CALL_METHOD {
                return self
                    .services
                    .call(
                        &context,
                        &call,
                        self.service_actor.clone(),
                        params,
                        &payload,
                    )
                    .await;
            }
            if let Some(operation) = super::usage::Method::parse(&method) {
                return self
                    .usage
                    .call(&call, &self.service_actor, operation, params, &payload)
                    .await;
            }
            if let Some(operation) = super::private_state::Method::parse(&method) {
                return self.private_state.call(operation, params, &payload).await;
            }
            if let Some(operation) = super::resources::Method::parse(&method) {
                return self
                    .resources
                    .call(&context, operation, params, &payload)
                    .await;
            }
            if let Some(operation) = super::keys::Method::parse(&method) {
                return self.keys.call(&context, operation, params, &payload).await;
            }
            if let Some(operation) = super::client::Method::parse(&method) {
                return self
                    .clients
                    .call(&context, &call, operation, params, payload)
                    .await;
            }
            if let Some(operation) = super::model::Method::parse(&method) {
                return self
                    .models
                    .call(&context, &call, operation, params, payload)
                    .await;
            }
            if method == host::AFFINITY_LOOKUP {
                return self.affinity.call(&context, params, &payload).await;
            }
            if let Some(operation) = super::data::Method::parse(&method) {
                return self.data.call(operation, params, &payload).await;
            }
            if let Some(operation) = super::backup::Method::parse(&method) {
                return super::backup::call(
                    self.services.backup.get(),
                    &context,
                    &call,
                    operation,
                    params,
                    &payload,
                )
                .await;
            }
            if let Some(operation) = super::accounts::Method::parse(&method) {
                return self
                    .accounts
                    .call(&context, scope, operation, params, &payload)
                    .await;
            }
            if method == host::PROXIES_LIST {
                return self.proxies.list(params, &payload).await;
            }
            let http = http::HttpCallbacks {
                client: &self.http,
                network: &self.network,
                call: &call,
                maximum_buffered_body_bytes: self.maximum_buffered_body_bytes,
                request_limits: &self.request_limits,
                accounts: &self.accounts,
                proxies: &self.proxies,
            };
            if let Some(operation) = upstream {
                return upstream::dispatch(&http, operation, params, payload)
                    .await
                    .inspect_err(|_| {
                        if let Some(managed) = &scope.upstream {
                            managed.replay.invalidate();
                        }
                    });
            }
            if let Some(operation) = http::Method::parse(&method) {
                return http.dispatch(operation, params, payload).await;
            }
            Err(PluginFault::new(
                ErrorCode::Unsupported,
                "host callback method is not supported",
            ))
        })
    }
}
