//! 将宿主允许的恢复路径交给插件重试策略裁决，并处理调用失败

use std::{sync::Arc, time::Duration};

use futures::future::BoxFuture;
use gateway_core::{
    engine::policy::{RequestPolicyFault, RetryDecision, RetryInput},
    upstream::UpstreamSendState,
};
use gateway_plugin_sdk::{
    SendState, Stage,
    call::policy::{RetryAction, RetryDecision as WireDecision, RetryDecisionRequest},
    client::methods,
};

use super::{DecisionCall, PolicyEntry};

pub(super) fn decide(
    entries: Arc<[PolicyEntry]>,
    input: RetryInput,
) -> BoxFuture<'static, Result<RetryDecision, RequestPolicyFault>> {
    Box::pin(async move {
        let started = tokio::time::Instant::now();
        let scope = input.scope();
        let matched = entries
            .iter()
            .filter(|entry| entry.scope.matches_policy(&entry.instance_id, scope));
        let timeout = matched
            .clone()
            .filter_map(|entry| entry.invocation.as_ref())
            .map(|invocation| invocation.session.budget(Stage::Retry))
            .max()
            .unwrap_or_default()
            .min(input.facts.remaining_deadline);
        for entry in matched {
            // 整条委托链共享预算，不能每个插件重新取得完整等待时间
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(RequestPolicyFault);
            }
            match tokio::time::timeout(remaining, call(entry, &input, remaining)).await {
                Ok(Ok(RetryDecision::Delegate)) => {}
                Ok(Ok(decision)) => return Ok(decision),
                Ok(Err(())) | Err(_) => {
                    tracing::warn!(
                        plugin_id = entry.plugin_id,
                        instance_id = entry.instance_id,
                        request_id = input.request_id.as_str(),
                        "插件重试策略调用失败，终止恢复"
                    );
                    return Err(RequestPolicyFault);
                }
            }
        }
        Ok(RetryDecision::Delegate)
    })
}

async fn call(
    entry: &PolicyEntry,
    input: &RetryInput,
    timeout: Duration,
) -> Result<RetryDecision, ()> {
    let invocation = entry.invocation.as_ref().ok_or(())?;
    let mut allowed_actions = vec![RetryAction::Stop];
    if input.facts.retry_allowed {
        allowed_actions.push(RetryAction::Retry);
    }
    let request = RetryDecisionRequest {
        request_id: input.request_id.as_str().to_owned(),
        attempt_index: input.facts.attempt_index.get(),
        provider: input.facts.provider.as_str().to_owned(),
        model: input.facts.model.clone(),
        error_kind: input.facts.error_kind.as_str().to_owned(),
        upstream_status: input.facts.upstream_status,
        send_state: match input.facts.send_state {
            UpstreamSendState::NotSent => SendState::NotSent,
            UpstreamSendState::Sent => SendState::Sent,
            UpstreamSendState::Ambiguous => SendState::Ambiguous,
        },
        remaining_routing_attempts: input.facts.remaining_routing_attempts,
        remaining_deadline_ms: u64::try_from(input.facts.remaining_deadline.as_millis())
            .unwrap_or(u64::MAX),
        allowed_actions,
    };
    let mut context = invocation.session.context(
        Stage::Retry,
        timeout.min(invocation.session.budget(Stage::Retry)),
    );
    let extensions = input.scope().extensions;
    context.request = crate::adapter::request_context(extensions.request());
    context.request_id = Some(request.request_id.clone());
    context.attempt_id = Some(format!("{}:{}", request.request_id, request.attempt_index));
    invocation
        .decide(
            methods::RETRY_DECISION,
            DecisionCall {
                context,
                extensions,
                effects: input.execution_effects(),
                request_body_limit: input.request_body_limit(),
                params: serde_json::to_value(request).map_err(|_| ())?,
                payload: bytes::Bytes::new(),
            },
            |decision| {
                Ok(match decision {
                    WireDecision::Delegate => RetryDecision::Delegate,
                    WireDecision::Stop => RetryDecision::Stop,
                    WireDecision::Retry => RetryDecision::Retry,
                })
            },
        )
        .await
}
