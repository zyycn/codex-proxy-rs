//! 按执行来源校验冻结身份并构造各自的 RPC 请求

use gateway_admin::model::plugin_provider::ProviderExecutionCheck;
use gateway_core::{
    engine::{AttemptContext, upstream_adapter::UpstreamAdapterInvocation},
    error::{ProviderError, ProviderErrorKind},
    upstream::UpstreamSendState,
};
use gateway_plugin_sdk::{
    CallContext,
    call::{
        provider,
        upstream_adapter::{
            EXECUTE_METHOD, UpstreamAdapterRequest, UpstreamContinuation, UpstreamTransport,
        },
    },
};
use secrecy::{ExposeSecret, SecretString};
use std::sync::Arc;

use super::{
    PluginUpstreamAdapter,
    failure::{authorization_error, fault_error, invalid},
};

/// 从本次租约取得的身份和定价，不得进入诊断或调用追踪
pub(crate) struct ProviderCall {
    pub(crate) check: ProviderExecutionCheck,
    pub(crate) operation: provider::OperationId,
    pub(crate) credential: SecretString,
    pub(crate) price: Option<provider::ProviderPrice>,
    pub(crate) multiplier_bps: u32,
}

/// 两类执行共享 RPC 事件流，只有上游适配器允许续接
pub(crate) enum Origin<'a> {
    Adapter(&'a PluginUpstreamAdapter),
    Provider(&'a ProviderCall),
}

pub(crate) struct Endpoint<'a> {
    pub(crate) origin: Origin<'a>,
    pub(crate) instance_id: &'a str,
    pub(crate) protocol: &'a str,
    pub(crate) transport: Option<UpstreamTransport>,
    pub(crate) session: &'a Arc<crate::RpcSession>,
    pub(crate) callbacks: &'a Arc<crate::callback::PluginCallbacks>,
    pub(crate) target: Option<&'a Arc<crate::upstream_target::UpstreamTarget>>,
    pub(crate) connections: &'a Arc<crate::callback::upstream::ConnectionPool>,
}

pub(crate) trait ManagedExecution: Send + Sync {
    fn endpoint(&self) -> Endpoint<'_>;
}

impl ManagedExecution for PluginUpstreamAdapter {
    fn endpoint(&self) -> Endpoint<'_> {
        Endpoint {
            origin: Origin::Adapter(self),
            instance_id: &self.instance_id,
            protocol: &self.declaration.protocol,
            transport: Some(self.declaration.transport),
            session: &self.session,
            callbacks: &self.callbacks,
            target: Some(&self.target),
            connections: &self.connections,
        }
    }
}

impl Endpoint<'_> {
    pub(super) fn transport_name(&self) -> &'static str {
        self.transport.map_or("plugin", UpstreamTransport::as_str)
    }

    pub(super) async fn validate(
        &self,
        invocation: &UpstreamAdapterInvocation,
    ) -> Result<(), ProviderError> {
        let invalid = || invalid(UpstreamSendState::NotSent);
        let upstream_model = invocation.metadata.upstream_model().ok_or_else(invalid)?;
        if invocation.operation.protocol() != self.protocol
            || invocation.metadata.account_id() != Some(invocation.account.account_id())
        {
            return Err(invalid());
        }
        let allowed = match self.origin {
            Origin::Adapter(adapter) => {
                let declaration = &adapter.declaration;
                invocation.metadata.provider().as_str() == declaration.provider.as_str()
                    && (declaration.account_ids.is_empty()
                        || declaration
                            .account_ids
                            .iter()
                            .any(|id| id == invocation.account.account_id().as_str()))
                    && declaration
                        .authentication_kinds
                        .iter()
                        .any(|kind| kind == invocation.account.authentication_kind())
            }
            Origin::Provider(call) => {
                let check = &call.check;
                check.provider_id == invocation.metadata.provider().as_str()
                    && check.model_id.as_deref() == Some(upstream_model.as_str())
                    && invocation.context.continuation().is_none()
                    && invocation
                        .operation
                        .provider_session_state(&check.provider_id)
                        .is_none()
            }
        };
        if !allowed {
            return Err(invalid());
        }
        // 准入后流可能长期未被轮询，首次交付凭据前重新确认冻结账号和分组授权
        if let Origin::Provider(call) = self.origin {
            authorize_provider_execution(self.callbacks, &invocation.context, &call.check).await?;
        }
        Ok(())
    }

    pub(super) fn request(
        &self,
        invocation: &UpstreamAdapterInvocation,
        context: &CallContext,
        request_body_limit: usize,
        continuation: Option<UpstreamContinuation>,
    ) -> Result<(&'static str, Vec<u8>), ProviderError> {
        let invalid = || invalid(UpstreamSendState::NotSent);
        let upstream_model = invocation.metadata.upstream_model().ok_or_else(invalid)?;
        let client_key_id = invocation.context.client_api_key_ref().as_str().to_owned();
        let account_id = invocation.account.account_id().as_str().to_owned();
        let credential_revision = invocation.account.credential_revision().get();
        let protocol = invocation.operation.protocol().to_owned();
        let client_transport = invocation.context.client_transport().as_str().to_owned();
        let fast_mode = invocation
            .context
            .fast_mode_for_account(invocation.account.account_id(), upstream_model.as_str())
            .as_str()
            .to_owned();
        let upstream_model = upstream_model.as_str().to_owned();
        let request_elapsed_ms =
            u64::try_from(invocation.context.timing_started_at().elapsed().as_millis())
                .unwrap_or(u64::MAX);
        let headers = invocation
            .headers
            .iter()
            .map(|header| (header.name().to_owned(), header.value().to_vec()))
            .collect();
        let body = invocation
            .operation
            .middleware_body()
            .map_err(|source| invalid().with_source(source))?;
        if body.len() > gateway_plugin_sdk::call::model::request_payload_limit(request_body_limit) {
            return Err(fault_error(
                crate::callback::request_limits::too_large(),
                UpstreamSendState::NotSent,
            ));
        }
        let (method, payload) = match self.origin {
            Origin::Adapter(adapter) => {
                invocation.context.trace().record(
                    "plugin.upstream",
                    serde_json::json!({
                        "instanceId": self.instance_id, "adapterId": adapter.declaration.id,
                        "generation": context.generation, "transport": self.transport_name()
                    }),
                );
                let request = UpstreamAdapterRequest {
                    adapter_id: adapter.declaration.id.clone(),
                    provider: adapter.declaration.provider,
                    upstream_model,
                    client_key_id,
                    account_id,
                    credential_revision,
                    protocol,
                    client_transport,
                    fast_mode,
                    request_elapsed_ms,
                    headers,
                    continuation,
                };
                (EXECUTE_METHOD, request.encode(body.to_vec()))
            }
            Origin::Provider(call) => {
                let request = provider::ProviderRequest {
                    provider_id: call.check.provider_id.clone(),
                    operation: call.operation.clone(),
                    authentication_kind: invocation.account.authentication_kind().to_owned(),
                    credential: serde_json::from_str(call.credential.expose_secret())
                        .map_err(|_| invalid())?,
                    price: call.price.clone(),
                    upstream_model,
                    client_key_id,
                    account_id,
                    credential_revision,
                    protocol,
                    client_transport,
                    fast_mode,
                    request_elapsed_ms,
                    headers,
                };
                invocation.context.trace().record(
                    "plugin.provider",
                    serde_json::json!({
                        "instanceId": self.instance_id, "providerId": request.provider_id,
                        "operation": request.operation,
                        "generation": context.generation, "transport": self.transport_name()
                    }),
                );
                (provider::EXECUTE_METHOD, request.encode(body.to_vec()))
            }
        };
        let payload = payload.map_err(|source| invalid().with_source(source))?;
        Ok((method, payload))
    }
}

pub(in crate::adapter) async fn authorize_provider_execution(
    callbacks: &crate::callback::PluginCallbacks,
    context: &AttemptContext,
    check: &ProviderExecutionCheck,
) -> Result<(), ProviderError> {
    if context.deadline().is_elapsed() {
        return Err(ProviderError::new(
            ProviderErrorKind::Timeout,
            UpstreamSendState::NotSent,
        ));
    }
    let access = callbacks.provider_access().map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::ProviderInfrastructureUnavailable,
            UpstreamSendState::NotSent,
        )
    })?;
    let authorize = access.authorize_provider_execution(callbacks.provider_owner(), check);
    tokio::select! {
        biased;
        () = context.cancellation().cancelled() => return Err(ProviderError::new(ProviderErrorKind::Cancelled, UpstreamSendState::NotSent)),
        () = context.deadline().wait() => return Err(ProviderError::new(ProviderErrorKind::Timeout, UpstreamSendState::NotSent)),
        result = authorize => result.map_err(authorization_error)?,
    }
    Ok(())
}
