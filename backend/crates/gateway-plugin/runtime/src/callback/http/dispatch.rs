//! 主动 HTTP 子调用只进入 API 分派端口，正文复用当前 RPC 的资源池
use crate::RpcReply;
use crate::callback::{CallResources, http::middleware, invalid, services::ServicePorts};
use gateway_core::engine::middleware::http as core;
use gateway_plugin_sdk::{CallContext, PluginFault, call::middleware::http as wire};

pub(in crate::callback) enum Internal<'a> {
    Dispatch,
    Body(&'a str),
}

impl<'a> Internal<'a> {
    pub(in crate::callback) fn parse(method: &'a str) -> Option<Self> {
        match method {
            wire::DISPATCH_METHOD => Some(Self::Dispatch),
            wire::BODY_READ_METHOD
            | wire::BODY_CLOSE_METHOD
            | wire::BODY_CREATE_METHOD
            | wire::BODY_WRITE_METHOD => Some(Self::Body(method)),
            _ => None,
        }
    }

    pub(in crate::callback) async fn call(
        self,
        services: &ServicePorts,
        context: &CallContext,
        call: &CallResources,
        params: serde_json::Value,
        payload: Vec<u8>,
    ) -> Result<RpcReply, PluginFault> {
        if let Self::Body(method) = self {
            return call.http_resources.call(method, params, payload).await;
        }
        let request: wire::Request = serde_json::from_value(params).map_err(|_| invalid())?;
        let method = request.method.parse().map_err(|_| invalid())?;
        let uri: http::Uri = request.uri.parse().map_err(|_| invalid())?;
        if uri.scheme().is_some() || uri.authority().is_some() || !uri.path().starts_with('/') {
            return Err(invalid());
        }
        let headers = middleware::headers(request.headers)?;
        let dispatcher = services.http()?;
        let settings = call
            .request_settings()
            .or_else(|| dispatcher.request_settings());
        let settings = middleware::resolve_settings(
            settings,
            request.settings,
            request.timeout_ms,
            &context.instance_id,
        )?;
        call.scope.check_child_depth(&context.instance_id)?;
        let origin = call.child_origin(context)?;
        let child = core::Context {
            plugin_instance_id: Some(context.instance_id.clone()),
            request_id: origin.request_id,
            call_id: uuid::Uuid::now_v7().to_string(),
            parent_call_id: Some(origin.call_id),
            extensions: origin.extensions,
            // 转交正文后由消费端持有原请求寿命，父 RPC End 只撤销新业务分派
            cancellation: call
                .scope
                .origin
                .as_ref()
                .map_or(origin.cancellation, |parent| {
                    parent.cancellation.child_token()
                }),
            plan: origin.plan,
        };
        let body = call.http_resources.body(request.body, payload).await?;
        let mut http = core::Request::new(body);
        *http.method_mut() = method;
        *http.uri_mut() = uri;
        *http.headers_mut() = headers;
        *http.version_mut() = middleware::version(request.version);
        http.extensions_mut().insert(settings);
        call.observe_dispatch()?;
        let response = dispatcher
            .dispatch(child, http)
            .await
            .map_err(|error| crate::callback::error::middleware(&error))?;
        call.http_resources.response(response)
    }
}
