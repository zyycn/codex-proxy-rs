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

// 领域只在这里接入一次，具体方法仍由所属处理器声明
macro_rules! resource_domains {
    ($($variant:ident => $domain:ident),+ $(,)?) => {
        enum Resource {
            Log,
            Middleware(Arc<dyn super::MiddlewareCallback>),
            Upstream(upstream::Method),
            Endpoint,
            Affinity,
            Proxies,
            $($variant(super::$domain::Method),)+
        }

        impl Resource {
            fn parse(method: &str) -> Option<Self> {
                match method {
                    ENDPOINT_READ => return Some(Self::Endpoint),
                    host::AFFINITY_LOOKUP => return Some(Self::Affinity),
                    host::PROXIES_LIST => return Some(Self::Proxies),
                    _ => {}
                }
                $(
                    if let Some(operation) = super::$domain::Method::parse(method) {
                        return Some(Self::$variant(operation));
                    }
                )+
                None
            }
        }
    };
}

resource_domains! {
    Provider => provider,
    Usage => usage,
    State => private_state,
    Managed => resources,
    Keys => keys,
    Client => client,
    Model => model,
    Data => data,
    Backup => backup,
    Accounts => accounts,
    Http => http,
}

enum Route<'a> {
    Resource(Resource),
    Service,
    InternalHttp(http::Internal<'a>),
}

impl<'a> Route<'a> {
    fn resolve(call: &CallResources, method: &'a str) -> Result<Self, PluginFault> {
        if method == host::LOG {
            // 日志在预留写入槽位时复核父调用，记录本身不改变受管 HTTP 的重放判断
            return Ok(Self::Resource(Resource::Log));
        }
        let upstream = upstream::Method::parse(method);
        {
            let state = call.active_state()?;
            // 未知方法也会中断受管 HTTP 重放
            if let Some(managed) = &call.scope.upstream
                && !upstream.is_some_and(upstream::Method::is_http)
            {
                managed.replay.invalidate();
            }
            if matches!(
                method,
                middleware_wire::NEXT_METHOD
                    | middleware_wire::BODY_READ_METHOD
                    | middleware_wire::BODY_FACTS_METHOD
                    | middleware_wire::BODY_CLOSE_METHOD
                    | middleware_wire::http::UPGRADE_METHOD
                    | middleware_wire::http::RECEIVE_METHOD
                    | middleware_wire::websocket::SEND_METHOD
            ) {
                let handler = state.middleware.clone().ok_or_else(denied)?;
                return Ok(Self::Resource(Resource::Middleware(handler)));
            }
        }
        if let Some(operation) = upstream {
            return Ok(Self::Resource(Resource::Upstream(operation)));
        }
        if method == services::CALL_METHOD {
            return Ok(Self::Service);
        }
        if let Some(operation) = http::Internal::parse(method) {
            return Ok(Self::InternalHttp(operation));
        }
        Resource::parse(method).map(Self::Resource).ok_or_else(|| {
            PluginFault::new(
                ErrorCode::Unsupported,
                "host callback method is not supported",
            )
        })
    }
}

impl CallbackHandler for PluginCallbacks {
    fn request_trace(&self, context: &CallContext) -> gateway_core::diagnostics::TraceContext {
        self.scope_trace(context)
    }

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
            if !call.scope.authorizes(&context) {
                return Err(denied());
            }
            match Route::resolve(&call, &method)? {
                Route::Resource(resource) => {
                    self.dispatch_resource(context, &call, resource, method, params, payload)
                        .await
                }
                Route::Service => {
                    self.services
                        .call(&context, &call, &self.service_actor, params, &payload)
                        .await
                }
                Route::InternalHttp(operation) => tokio::select! {
                    biased;
                    () = call.cancellation.cancelled() => Err(PluginFault::new(ErrorCode::Cancelled, "HTTP callback cancelled")),
                    result = operation.call(&self.services, &context, &call, params, payload) => result,
                },
            }
        })
    }
}

impl PluginCallbacks {
    async fn dispatch_resource(
        &self,
        context: CallContext,
        call: &Arc<CallResources>,
        resource: Resource,
        method: String,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> Result<RpcReply, PluginFault> {
        match resource {
            Resource::Log => self.log.record(call, context, params, &payload),
            Resource::Middleware(handler) => handler.invoke(method, params, payload).await,
            Resource::Endpoint => super::endpoint::read(call, params, &payload).await,
            Resource::Affinity => self.affinity.call(&context, params, &payload).await,
            Resource::Proxies => self.proxies.list(params, &payload).await,
            Resource::Provider(op) => self.provider_call(&context, op, params, &payload).await,
            Resource::Usage(op) => {
                self.usage
                    .call(call, &self.service_actor, op, params, &payload)
                    .await
            }
            Resource::State(op) => self.private_state.call(op, params, &payload).await,
            Resource::Managed(op) => self.resources.call(&context, op, params, &payload).await,
            Resource::Keys(op) => self.keys.call(&context, op, params, &payload).await,
            Resource::Client(op) => self.clients.call(&context, call, op, params, payload).await,
            Resource::Model(op) => self.models.call(&context, call, op, params, payload).await,
            Resource::Data(op) => self.data.call(op, params, &payload).await,
            Resource::Backup(op) => {
                super::backup::call(
                    self.services.backup.get(),
                    &context,
                    call,
                    op,
                    params,
                    &payload,
                )
                .await
            }
            Resource::Accounts(op) => {
                self.accounts
                    .call(&context, &call.scope, op, params, &payload)
                    .await
            }
            Resource::Upstream(op) => {
                upstream::dispatch(&self.http_callbacks(call), op, params, payload)
                    .await
                    .inspect_err(|_| {
                        if let Some(managed) = &call.scope.upstream {
                            managed.replay.invalidate();
                        }
                    })
            }
            Resource::Http(op) => {
                self.http_callbacks(call)
                    .dispatch(op, params, payload)
                    .await
            }
        }
    }

    fn http_callbacks<'a>(&'a self, call: &'a CallResources) -> http::HttpCallbacks<'a> {
        http::HttpCallbacks {
            client: &self.http,
            network: &self.network,
            call,
            maximum_buffered_body_bytes: self.maximum_buffered_body_bytes,
            request_limits: &self.request_limits,
            accounts: &self.accounts,
            proxies: &self.proxies,
        }
    }
}
