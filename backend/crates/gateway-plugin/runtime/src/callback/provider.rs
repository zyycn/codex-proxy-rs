//! 独立 Provider 的账号、凭据、分组和目录回调

use std::{collections::BTreeSet, sync::Arc};

use gateway_admin::{
    model::{
        AdminError, AdminErrorKind, plugin_provider as domain,
        plugin_resources::PluginResourceOwner,
    },
    ports::plugin_resources::PluginResourceAccess,
};
use gateway_core::account::OutboundProxy;
use gateway_plugin_sdk::{
    CallContext, PluginFault,
    call::{catalog::ModelPresentation, middleware::RequestFeature, provider as wire},
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{
    PluginCallbacks,
    admin::{encode, map_admin_error, mutation_context},
    denied, invalid,
};
use crate::{RpcReply, provider_catalog};

pub(super) struct ProviderScope {
    authentication_kinds: Vec<String>,
    registered_accounts: BTreeSet<String>,
}

super::dispatch::methods! {
    Accounts => wire::LIST_PROVIDER_ACCOUNTS,
    Save => wire::SAVE_PROVIDER_ACCOUNT,
    Delete => wire::DELETE_PROVIDER_ACCOUNT,
    Credential => wire::PROVIDER_CREDENTIAL,
    Groups => wire::LIST_PROVIDER_GROUPS,
    ChangeGroups => wire::CHANGE_PROVIDER_GROUPS,
    Models => wire::PROVIDER_MODELS,
    Publish => wire::PUBLISH_PROVIDER_MODELS,
}

impl PluginCallbacks {
    pub(crate) fn set_provider_registration(
        &self,
        registration: &wire::ProviderRegistration,
    ) -> Result<(), AdminError> {
        self.provider
            .set(ProviderScope {
                authentication_kinds: registration.authentication_kinds.clone(),
                registered_accounts: registration
                    .models
                    .iter()
                    .flat_map(|model| model.account_ids.iter().cloned())
                    .collect(),
            })
            .map_err(|_| AdminError::conflict("实例已注册 Provider"))
    }

    // 保存账号和删除引用校验依赖注册声明；查询可在声明生成时读取所属实例的资源
    fn provider_scope(&self) -> Result<&ProviderScope, PluginFault> {
        self.provider.get().ok_or_else(denied)
    }

    pub(crate) fn provider_access(&self) -> Result<Arc<dyn PluginResourceAccess>, PluginFault> {
        self.resources.access()
    }

    pub(crate) fn provider_owner(&self) -> &PluginResourceOwner {
        &self.resources.owner
    }

    pub(crate) async fn resolve_provider_proxy(
        &self,
        id: &str,
    ) -> Result<Option<OutboundProxy>, AdminError> {
        match self.proxies.resolve(id).await {
            Ok(proxy) => Ok(Some(proxy)),
            Err(error)
                if matches!(
                    error.kind(),
                    AdminErrorKind::Invalid | AdminErrorKind::NotFound
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn provider_call(
        &self,
        context: &CallContext,
        method: Method,
        params: Value,
        payload: &[u8],
    ) -> Result<RpcReply, PluginFault> {
        let owner = self.provider_owner();
        let access = self.provider_access()?;
        if params != serde_json::json!({}) {
            return Err(invalid());
        }
        match method {
            Method::Accounts => {
                empty(payload)?;
                let accounts = access
                    .list_provider_accounts(owner)
                    .await
                    .map_err(map_admin_error)?;
                encode(&accounts.into_iter().map(account).collect::<Vec<_>>())
            }
            Method::Save => {
                let command = save_command(decode(payload)?, self.provider_scope()?)?;
                let saved = access
                    .save_provider_account(owner, command, &mutation_context(context))
                    .await
                    .map_err(map_admin_error)?;
                encode(&account(saved))
            }
            Method::Delete => {
                let input: wire::DeleteProviderAccount = decode(payload)?;
                // 即使发布了覆盖目录，下一次启动仍需校验默认目录的账号归属
                if self
                    .provider_scope()?
                    .registered_accounts
                    .contains(&input.account_id)
                {
                    return Err(map_admin_error(AdminError::conflict(
                        "默认模型目录仍在使用该账号",
                    )));
                }
                let command = domain::DeleteProviderAccount {
                    account_id: input.account_id,
                    expected_revision: input.expected_revision,
                };
                access
                    .delete_provider_account(owner, command, &mutation_context(context))
                    .await
                    .map_err(map_admin_error)?;
                encode(&())
            }
            Method::Credential => {
                let input: wire::ProviderCredentialRequest = decode(payload)?;
                let query = domain::ProviderCredentialRequest {
                    account_id: input.account_id,
                    credential_revision: input.credential_revision,
                };
                let secret = access
                    .provider_credential(owner, query)
                    .await
                    .map_err(map_admin_error)?;
                let credential: wire::ProviderCredential =
                    decode(secret.expose_secret().as_bytes())?;
                encode(&credential)
            }
            Method::Groups => {
                empty(payload)?;
                let groups = access
                    .list_provider_groups(owner)
                    .await
                    .map_err(map_admin_error)?;
                encode(
                    &groups
                        .into_iter()
                        .map(|group| wire::ProviderGroup {
                            id: group.id,
                            name: group.name,
                            enabled: group.enabled,
                            key_count: group.key_count,
                        })
                        .collect::<Vec<_>>(),
                )
            }
            Method::ChangeGroups => {
                let input: wire::ChangeProviderGroups = decode(payload)?;
                let command = domain::ChangeProviderGroups {
                    account_id: input.account_id,
                    expected_revision: input.expected_revision,
                    group_ids: input.group_ids,
                };
                let changed = access
                    .change_provider_groups(owner, command, &mutation_context(context))
                    .await
                    .map_err(map_admin_error)?;
                encode(&account(changed))
            }
            Method::Models => {
                empty(payload)?;
                catalog(
                    access
                        .provider_models(owner)
                        .await
                        .map_err(map_admin_error)?,
                )
            }
            Method::Publish => {
                let input: wire::PublishProviderModels = decode(payload)?;
                provider_catalog::validate_models(&input.models).map_err(map_admin_error)?;
                let command = domain::PublishProviderModels {
                    expected_revision: input.expected_revision,
                    models: input
                        .models
                        .into_iter()
                        .map(model_to_admin)
                        .collect::<Result<_, _>>()?,
                };
                catalog(
                    access
                        .publish_provider_models(owner, command, &mutation_context(context))
                        .await
                        .map_err(map_admin_error)?,
                )
            }
        }
    }
}

fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T, PluginFault> {
    serde_json::from_slice(payload).map_err(|_| invalid())
}

fn empty(payload: &[u8]) -> Result<(), PluginFault> {
    if decode::<Value>(payload)? != serde_json::json!({}) {
        return Err(invalid());
    }
    Ok(())
}

fn account(value: domain::ProviderAccount) -> wire::ProviderAccount {
    wire::ProviderAccount {
        account_id: value.account_id,
        resource_key: value.resource_key,
        name: value.name,
        enabled: value.enabled,
        authentication_kind: value.authentication_kind,
        credential_revision: value.credential_revision,
        revision: value.revision,
        group_ids: value.group_ids,
        max_concurrency: value.max_concurrency,
        requests_per_minute: value.requests_per_minute,
        proxy_id: value.proxy_id,
        expires_at_ms: value.expires_at_ms,
        unavailable_until_ms: value.unavailable_until_ms,
    }
}

fn save_command(
    input: wire::SaveProviderAccount,
    scope: &ProviderScope,
) -> Result<domain::SaveProviderAccount, PluginFault> {
    if !scope
        .authentication_kinds
        .contains(&input.authentication_kind)
    {
        return Err(invalid());
    }
    let credential = input
        .credential
        .map(|value| {
            serde_json::to_string(&value)
                .map(SecretString::from)
                .map_err(|_| invalid())
        })
        .transpose()?;
    Ok(domain::SaveProviderAccount {
        resource_key: input.resource_key,
        name: input.name,
        enabled: input.enabled,
        authentication_kind: input.authentication_kind,
        max_concurrency: input.max_concurrency,
        requests_per_minute: input.requests_per_minute,
        proxy_id: input.proxy_id,
        expires_at_ms: input.expires_at_ms,
        unavailable_until_ms: input.unavailable_until_ms,
        expected_revision: input.expected_revision,
        credential,
    })
}

// Admin 单独校验模型身份和账号归属，其他字段只在 Runtime 解释
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    operations: Vec<wire::OperationId>,
    features: Vec<RequestFeature>,
    max_output_tokens: Option<u64>,
    presentation: ModelPresentation,
    price: Option<wire::ProviderPrice>,
}

fn model_to_admin(model: wire::ProviderModel) -> Result<domain::ProviderModel, PluginFault> {
    let definition = serde_json::to_value(Definition {
        operations: model.operations,
        features: model.features,
        max_output_tokens: model.max_output_tokens,
        presentation: model.presentation,
        price: model.price,
    })
    .map_err(|_| invalid())?;
    Ok(domain::ProviderModel {
        id: model.id,
        upstream_model: model.upstream_model,
        account_ids: model.account_ids,
        definition,
    })
}

pub(crate) fn model_from_admin(
    model: domain::ProviderModel,
) -> Result<wire::ProviderModel, AdminError> {
    let definition: Definition = serde_json::from_value(model.definition)
        .map_err(|_| AdminError::invalid("Provider 模型目录格式无效"))?;
    Ok(wire::ProviderModel {
        id: model.id,
        upstream_model: model.upstream_model,
        account_ids: model.account_ids,
        operations: definition.operations,
        features: definition.features,
        max_output_tokens: definition.max_output_tokens,
        presentation: definition.presentation,
        price: definition.price,
    })
}

fn catalog(value: domain::ProviderCatalog) -> Result<RpcReply, PluginFault> {
    encode(&wire::ProviderCatalog {
        revision: value.revision,
        models: value
            .models
            .into_iter()
            .map(model_from_admin)
            .collect::<Result<_, _>>()
            .map_err(map_admin_error)?,
    })
}
