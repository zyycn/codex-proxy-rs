//! 编译插件客户端认证绑定，并将认证结果映射为宿主身份

use std::{collections::BTreeMap, sync::Arc};

use futures::future::BoxFuture;
use gateway_admin::model::{
    AdminError,
    plugins::instances::{
        PluginCapabilityBinding, PluginFailurePolicy, PluginFrontendIdentityBinding, PluginInstance,
    },
    problem::RuntimeError,
};
use gateway_core::{
    engine::authentication::{
        ClientAuthenticationRequest, FrontendAuthenticationDecision, FrontendAuthenticationError,
        FrontendAuthenticationPlan,
    },
    policy::ClientApiKeyId,
};
use gateway_plugin_sdk::{
    Stage,
    call::frontend_authentication::{
        FrontendAuthenticationIdentifier, FrontendAuthenticationRequest,
        FrontendAuthenticationResult,
    },
};

use crate::{RpcSession, callback::PluginCallbacks};

#[derive(Clone)]
pub(crate) struct FrontendAuthenticationEntry {
    identities: BTreeMap<String, ClientApiKeyId>,
    exclusive: bool,
    invocation: Option<(Arc<RpcSession>, Arc<PluginCallbacks>)>,
}

pub(crate) async fn prepare_entry(
    compiled: Option<CompiledBinding>,
    session: Arc<RpcSession>,
    callbacks: Arc<PluginCallbacks>,
) -> Result<Option<FrontendAuthenticationEntry>, AdminError> {
    let Some(compiled) = compiled else {
        return Ok(None);
    };
    let reply = session
        .call(
            gateway_plugin_sdk::client::methods::FRONTEND_IDENTIFIER.name(),
            session.context(Stage::Registration, session.budget(Stage::Registration)),
            serde_json::json!({}),
            Vec::new(),
        )
        .await
        .map_err(|_| RuntimeError::AuthRegistrationFailed)?;
    let identifier: FrontendAuthenticationIdentifier =
        serde_json::from_value(reply.result).map_err(|_| RuntimeError::InvalidAuthRegistration)?;
    if !valid_identifier(&identifier.identifier) {
        return Err(RuntimeError::InvalidAuthenticatorId.into());
    }
    Ok(Some(FrontendAuthenticationEntry {
        identities: compiled.identities,
        exclusive: compiled.exclusive,
        invocation: Some((session, callbacks)),
    }))
}

/// 认证器恢复失败仍占据认证入口，不能静默改走其他认证路径
pub(crate) fn unavailable_entry(instance: &PluginInstance) -> Option<FrontendAuthenticationEntry> {
    instance
        .bindings
        .iter()
        .find(|binding| binding.stage == "authentication")
        .map(|binding| FrontendAuthenticationEntry {
            identities: BTreeMap::new(),
            exclusive: binding.failure_policy == PluginFailurePolicy::Reject,
            invocation: None,
        })
}

pub(crate) struct CompiledBinding {
    exclusive: bool,
    identities: BTreeMap<String, ClientApiKeyId>,
}

pub(crate) fn compile_binding(
    binding: &PluginCapabilityBinding,
) -> Result<CompiledBinding, AdminError> {
    if !binding.client_key_ids.is_empty()
        || !binding.account_group_ids.is_empty()
        || !binding.provider_ids.is_empty()
        || !binding.models.is_empty()
    {
        return Err(RuntimeError::AuthScopeUnsupported.into());
    }
    // 只有认证器主动返回未匹配时，才按管理员配置决定是否允许原生认证
    let exclusive = match binding.failure_policy {
        PluginFailurePolicy::Reject => true,
        PluginFailurePolicy::Delegate => false,
        PluginFailurePolicy::Observe => {
            return Err(RuntimeError::InvalidAuthPolicy.into());
        }
    };
    Ok(CompiledBinding {
        exclusive,
        identities: compile_identities(&binding.identity_bindings)?,
    })
}

fn compile_identities(
    bindings: &[PluginFrontendIdentityBinding],
) -> Result<BTreeMap<String, ClientApiKeyId>, AdminError> {
    let (min, max) = (1, 256);
    if !(min..=max).contains(&bindings.len()) {
        return Err(RuntimeError::AuthBindingRange { min, max }.into());
    }
    let mut identities = BTreeMap::new();
    for binding in bindings {
        if binding.principal.trim() != binding.principal
            || binding.principal.is_empty()
            || binding.principal.len() > 256
            || binding.principal.chars().any(char::is_control)
        {
            return Err(RuntimeError::InvalidPrincipal.into());
        }
        let key = ClientApiKeyId::new(binding.client_key_id.clone())
            .map_err(|_| RuntimeError::InvalidAuthKeyId)?;
        if identities.insert(binding.principal.clone(), key).is_some() {
            return Err(RuntimeError::DuplicatePrincipal.into());
        }
    }
    Ok(identities)
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_lowercase()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte))
}

pub(crate) struct PluginFrontendAuthenticationPlan {
    entry: FrontendAuthenticationEntry,
}

impl PluginFrontendAuthenticationPlan {
    pub(crate) fn compile(
        mut entries: Vec<FrontendAuthenticationEntry>,
    ) -> Result<Option<Arc<Self>>, AdminError> {
        match entries.len() {
            0 => Ok(None),
            1 => Ok(Some(Arc::new(Self {
                entry: entries.pop().expect("one entry was checked"),
            }))),
            _ => Err(RuntimeError::AuthPluginConflict.into()),
        }
    }
}

impl FrontendAuthenticationPlan for PluginFrontendAuthenticationPlan {
    fn authenticate<'a>(
        &'a self,
        request: &'a ClientAuthenticationRequest,
    ) -> BoxFuture<'a, Result<FrontendAuthenticationDecision, FrontendAuthenticationError>> {
        Box::pin(async move {
            let (session, callbacks) = self
                .entry
                .invocation
                .as_ref()
                .ok_or(FrontendAuthenticationError)?;
            let mut context =
                session.context(Stage::Authentication, session.budget(Stage::Authentication));
            context.request = crate::adapter::request_context(request.request_context());
            context.request_id = request.invocation().map(|origin| origin.request_id.clone());
            let _scope = callbacks
                .prepare_frontend_authentication(&context, request)
                .map_err(|_| FrontendAuthenticationError)?;
            let input = FrontendAuthenticationRequest {
                authorization: request.authorization().to_owned(),
            };
            let invocation = session.call(
                gateway_plugin_sdk::client::methods::FRONTEND_AUTHENTICATE.name(),
                context,
                serde_json::json!({}),
                serde_json::to_vec(&input).map_err(|_| FrontendAuthenticationError)?,
            );
            let reply = if let Some(origin) = request.invocation() {
                tokio::select! {
                    biased;
                    () = origin.cancellation.cancelled() => return Err(FrontendAuthenticationError),
                    reply = invocation => reply,
                }
            } else {
                invocation.await
            }
            .map_err(|_| FrontendAuthenticationError)?;
            let result: FrontendAuthenticationResult =
                serde_json::from_slice(&reply.payload).map_err(|_| FrontendAuthenticationError)?;
            match result {
                FrontendAuthenticationResult::Authenticated { principal }
                    if valid_principal(&principal) =>
                {
                    Ok(FrontendAuthenticationDecision::Authenticated { principal })
                }
                FrontendAuthenticationResult::Authenticated { .. } => {
                    Err(FrontendAuthenticationError)
                }
                FrontendAuthenticationResult::NotMatched {} => {
                    Ok(FrontendAuthenticationDecision::NotMatched)
                }
                FrontendAuthenticationResult::Rejected {} => {
                    Ok(FrontendAuthenticationDecision::Rejected)
                }
            }
        })
    }

    fn client_key_id(&self, principal: &str) -> Option<ClientApiKeyId> {
        self.entry.identities.get(principal).cloned()
    }

    fn exclusive(&self) -> bool {
        self.entry.exclusive
    }
}

fn valid_principal(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.trim() == value
        && !value.chars().any(char::is_control)
}
