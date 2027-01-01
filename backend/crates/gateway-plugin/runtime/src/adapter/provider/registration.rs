//! 将平台静态声明与本次发布的账号及目录合并，进程复用时重新冻结可变事实

use super::PluginProvider;
use crate::{
    RpcSession,
    adapter::{catalog, read_registration},
    callback::PluginCallbacks,
    provider_catalog::{validate_models, validate_price},
    upstream_target::UpstreamTarget,
};
use gateway_admin::model::{
    AdminError,
    plugin_provider::{ProviderSnapshot, valid_authentication_kind, valid_provider_id},
    plugins::instances::PluginInstance,
};
use gateway_core::{
    account::ProviderAccountId,
    concurrency::ConcurrencyWaitQueue,
    operation::OperationKind,
    provider_ports::{ProviderCooldownPort, ProviderLeasePort, ProviderSessionAffinityPort},
    routing::{
        ContributedModel, ContributedProvider, EndpointAccount, EndpointRegistry, ProviderEndpoint,
        ProviderKind, PublicModelId, UpstreamModelId,
    },
};
use gateway_plugin_sdk::{
    Capability, Manifest,
    call::provider::{self, OperationId, ProviderRegistration, REGISTER_METHOD},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub(crate) struct RegisteredProvider {
    plugin_id: String,
    instance_id: String,
    contribution_id: String,
    registration: ProviderRegistration,
    target: Option<Arc<UpstreamTarget>>,
    session: Arc<RpcSession>,
    callbacks: Arc<PluginCallbacks>,
}

pub(crate) async fn prepare(
    manifest: &Manifest,
    plugin_id: String,
    instance: &PluginInstance,
    session: &Arc<RpcSession>,
    callbacks: &Arc<PluginCallbacks>,
) -> Result<Option<RegisteredProvider>, AdminError> {
    let Some(contribution) = manifest.contributes.get(&Capability::Provider) else {
        return Ok(None);
    };
    let registration: ProviderRegistration =
        read_registration(session, REGISTER_METHOD, "Provider").await?;
    if !valid_provider_id(&registration.provider_id)
        || instance
            .configuration
            .get("provider_id")
            .and_then(serde_json::Value::as_str)
            != Some(registration.provider_id.as_str())
    {
        return Err(AdminError::invalid("Provider 平台标识无效或与实例配置不符"));
    }
    if registration.display_name.trim().is_empty()
        || registration.display_name.chars().count() > 128
        || registration
            .authentication_kinds
            .iter()
            .collect::<BTreeSet<_>>()
            .len()
            != registration.authentication_kinds.len()
        || registration.display_name.chars().any(char::is_control)
        || registration.protocol.trim().is_empty()
        || registration.protocol.len() > 64
        || registration.protocol.starts_with("__")
        || registration.protocol.chars().any(char::is_control)
        || (registration.authentication_kinds.is_empty()
            && (registration.endpoints.is_empty()
                || registration
                    .endpoints
                    .iter()
                    .any(|route| route.account != provider::EndpointAccount::None)))
        || registration
            .authentication_kinds
            .iter()
            .any(|kind| !valid_authentication_kind(kind))
    {
        return Err(AdminError::invalid("Provider 名称、协议或认证方式无效"));
    }
    let target = registration
        .upstream
        .as_ref()
        .map(|upstream| UpstreamTarget::new(&upstream.base_url, &upstream.paths).map(Arc::new))
        .transpose()?;
    validate_models(&registration.models)?;
    let provider = ProviderKind::new(registration.provider_id.clone())
        .map_err(|_| AdminError::invalid("Provider 平台标识无效"))?;
    for endpoint in &registration.endpoints {
        validate_price(endpoint.price.as_ref())?;
    }
    // 单实例的声明错误在挂载前暴露，避免一条坏模板拖垮整份恢复快照
    EndpointRegistry::new(
        registration
            .endpoints
            .iter()
            .map(|route| (provider.clone(), endpoint(route))),
    )
    .map_err(|_| {
        AdminError::invalid("Provider 端点声明无效或冲突，请检查请求方法、路径模板和账号绑定参数")
    })?;
    callbacks.set_provider_registration(&registration)?;
    Ok(Some(RegisteredProvider {
        plugin_id,
        instance_id: instance.id.clone(),
        contribution_id: contribution.id.clone(),
        registration,
        target,
        session: Arc::clone(session),
        callbacks: Arc::clone(callbacks),
    }))
}

impl RegisteredProvider {
    pub(crate) fn check_authentication(&self, kinds: &[String]) -> Result<(), AdminError> {
        if kinds
            .iter()
            .any(|kind| !self.registration.authentication_kinds.contains(kind))
        {
            return Err(AdminError::invalid(
                "目标版本不支持已有账号的认证方式，请先在原版本更新账号",
            ));
        }
        Ok(())
    }

    pub(crate) fn freeze(
        &self,
        snapshot: ProviderSnapshot,
        leases: Arc<dyn ProviderLeasePort>,
        queue: Arc<ConcurrencyWaitQueue<ProviderAccountId>>,
        affinity: Arc<dyn ProviderSessionAffinityPort>,
        cooldowns: Arc<dyn ProviderCooldownPort>,
        outbound: gateway_core::account::AccountOutboundPolicy,
    ) -> Result<(ContributedProvider, PluginProvider), AdminError> {
        let mut registration = self.registration.clone();
        if snapshot.catalog.revision != 0 {
            registration.models = snapshot
                .catalog
                .models
                .into_iter()
                .map(crate::callback::model_from_admin)
                .collect::<Result<_, _>>()?;
            validate_models(&registration.models)?;
        }
        let provider = ProviderKind::new(registration.provider_id.clone())
            .map_err(|_| AdminError::invalid("Provider 标识无效"))?;
        let owned = snapshot
            .account_ids
            .into_iter()
            .map(ProviderAccountId::new)
            .collect::<Result<BTreeSet<_>, _>>()
            .map(Arc::new)
            .map_err(|_| AdminError::invalid("Provider 账号标识无效"))?;
        if self
            .registration
            .models
            .iter()
            .flat_map(|model| &model.account_ids)
            .any(|account| {
                !ProviderAccountId::new(account.clone()).is_ok_and(|id| owned.contains(&id))
            })
        {
            return Err(AdminError::invalid(
                "Provider 注册目录引用了不属于当前实例的账号",
            ));
        }
        let mut targets = BTreeMap::new();
        let mut models = Vec::with_capacity(registration.models.len());
        for model in &registration.models {
            let id = PublicModelId::new(format!("{}/{}", provider.as_str(), model.id))
                .map_err(|_| AdminError::invalid("Provider 模型限定名无效"))?;
            let upstream = UpstreamModelId::new(model.upstream_model.clone())
                .map_err(|_| AdminError::invalid("Provider 上游模型名无效"))?;
            let accounts = if model.account_ids.is_empty() {
                Arc::clone(&owned)
            } else {
                model
                    .account_ids
                    .iter()
                    .map(|account| {
                        ProviderAccountId::new(account.clone())
                            .ok()
                            .filter(|id| owned.contains(id))
                            .ok_or_else(|| {
                                AdminError::invalid("Provider 模型引用了不属于当前实例的账号")
                            })
                    })
                    .collect::<Result<BTreeSet<_>, _>>()
                    .map(Arc::new)?
            };
            targets.insert(id.clone(), upstream);
            models.push(ContributedModel {
                owner: self.instance_id.clone(),
                provider: provider.clone(),
                protocol: registration.protocol.clone(),
                id,
                accounts,
                capabilities: catalog::capabilities(
                    model.operations.iter().filter_map(standard_operation),
                    &model.features,
                    model.max_output_tokens,
                )
                .with_endpoint_operations(model.operations.iter().map(|id| id.as_str().to_owned())),
                presentation: catalog::presentation(model.presentation.clone()),
            });
        }
        let contribution = ContributedProvider {
            owner: self.instance_id.clone(),
            plugin_id: self.plugin_id.clone(),
            provider: provider.clone(),
            models: targets,
        };
        Ok((
            contribution,
            PluginProvider {
                provider,
                registration,
                instance_id: self.instance_id.clone(),
                contribution_id: self.contribution_id.clone(),
                target: self.target.clone(),
                session: self.session.clone(),
                callbacks: self.callbacks.clone(),
                connections: Arc::default(),
                leases,
                queue,
                affinity,
                cooldowns,
                outbound,
                models,
                catalog_revision: snapshot.catalog.revision,
            },
        ))
    }
}

// 只有标准协议转换需要识别操作，端点按作者的完整标识分派
fn standard_operation(id: &OperationId) -> Option<OperationKind> {
    match id.as_str() {
        OperationId::GENERATE => Some(OperationKind::Generate),
        OperationId::GENERATE_IMAGE => Some(OperationKind::GenerateImage),
        OperationId::SEARCH => Some(OperationKind::Search),
        OperationId::COUNT_TOKENS => Some(OperationKind::CountTokens),
        _ => None,
    }
}

pub(super) fn endpoint(route: &provider::ProviderEndpoint) -> ProviderEndpoint {
    ProviderEndpoint {
        method: route.method.clone(),
        path: route.path.clone(),
        operation: route.operation.as_str().to_owned(),
        model: route.model.clone(),
        account: match &route.account {
            provider::EndpointAccount::None => EndpointAccount::None,
            provider::EndpointAccount::Schedule => EndpointAccount::Schedule,
            provider::EndpointAccount::Bound { parameter } => EndpointAccount::Bound {
                parameter: parameter.clone(),
            },
        },
        websocket: route.websocket,
    }
}

impl PluginProvider {
    /// 目录重发可以单独下架操作。只给当前有目标的端点发布入口，纯服务不依赖目录
    pub(crate) fn endpoints(&self) -> impl Iterator<Item = (ProviderKind, ProviderEndpoint)> {
        self.registration
            .endpoints
            .iter()
            .filter(|route| {
                route.model.as_deref().is_none_or(|name| {
                    self.registration.models.iter().any(|model| {
                        (name == "$model" || name == model.id)
                            && model.operations.contains(&route.operation)
                    })
                })
            })
            .map(|route| (self.provider.clone(), endpoint(route)))
    }
}
