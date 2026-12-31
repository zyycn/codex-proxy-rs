//! 服务组合与 HTTP 使用相同续体；不在这里解释操作参数或执行管理业务

use std::sync::Arc;

use super::MiddlewareEntry;
use crate::callback::services::Invocation;
use gateway_core::engine::middleware::service as core;
use gateway_plugin_sdk::{
    Stage,
    call::{middleware::HANDLE_METHOD, services as wire},
};

pub(super) async fn invoke(
    entry: Arc<MiddlewareEntry>,
    context: core::Context,
    input: core::Value,
    next: core::Next,
) -> Result<core::Value, core::Error> {
    let ports = entry
        .invocation
        .as_ref()
        .ok_or_else(|| core::Error::unavailable("服务中间件不可用"))?;
    let invocation = Invocation::new(next);
    let mut call = ports
        .session
        .context(Stage::Service, ports.session.budget(Stage::Service));
    call.request = crate::adapter::request_context(context.extensions.request());
    call.request_id = Some(context.request_id.clone());
    let _binding = ports
        .callbacks
        .bind_invocation(
            &call,
            Some(crate::callback::InvocationContext {
                request_id: context.request_id.clone(),
                call_id: context.call_id.clone(),
                cancellation: context.cancellation.clone(),
                plan: Some(context.plan.clone()),
                extensions: context.extensions.clone(),
                effects: None,
            }),
            context.extensions.clone(),
            invocation.clone(),
        )
        .map_err(|_| core::Error::unavailable("服务调用上下文不可用"))?;
    let request = wire::Call {
        operation: context.operation.into(),
        input,
        request_id: context.request_id,
        call_id: context.call_id,
        parent_call_id: context.parent_call_id,
    };
    let result = tokio::select! {
        biased;
        () = context.cancellation.cancelled() => return Err(core::Error::unavailable("服务调用已取消")),
        reply = ports.session.call(HANDLE_METHOD, call, serde_json::to_value(request).map_err(|_| core::Error::invalid("服务输入编码失败"))?, Vec::new()) => reply,
    };
    // 有效业务响应允许插件主动恢复错误，RPC 或解码失败时保留下游原错
    let reply = result.map_err(|error| {
        invocation.downstream_error.take().unwrap_or_else(|| {
            let fault = crate::callback::error::rpc(&error);
            core::Error {
                kind: "unavailable".into(),
                message: fault.message.clone(),
                details: Some(serde_json::json!(fault)),
            }
        })
    })?;
    let invalid = || {
        invocation
            .downstream_error
            .or(core::Error::invalid("服务结果类型无效"))
    };
    if !reply.payload.is_empty() {
        return Err(invalid());
    }
    let response: wire::Response = ports
        .session
        .decode_response(Stage::Service, reply.result)
        .map_err(|_| invalid())?;
    response.map_err(|error| core::Error {
        kind: error.kind,
        message: error.message,
        details: error.details,
    })
}
