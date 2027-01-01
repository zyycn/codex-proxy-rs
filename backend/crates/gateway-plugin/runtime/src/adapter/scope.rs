//! 编译插件绑定范围，并匹配身份、Provider、模型与调用场景

use std::collections::BTreeSet;

use gateway_admin::model::{
    AdminError,
    plugins::instances::{PluginCapabilityBinding, PluginFailurePolicy},
};
use gateway_core::{
    engine::{
        observation::{RequestObservation, WebSocketResponseObservation},
        policy::RequestPolicyScope,
    },
    identity::ProviderKind,
    policy::ClientApiKeyId,
    routing::{AccountGroupId, PublicModelId},
};
use gateway_plugin_sdk::Stage;

/// 由 Admin 已冻结引用编译出的通用请求绑定范围
///
/// 组条件采用“任一命中”；同一 Key 可以同时属于多个组，因此不同组集合不能单独证明两个
/// 调度绑定互斥
#[derive(Clone, Default)]
pub(crate) struct BindingScope {
    client_keys: BTreeSet<ClientApiKeyId>,
    account_groups: BTreeSet<AccountGroupId>,
    providers: BTreeSet<ProviderKind>,
    models: BTreeSet<String>,
}

impl BindingScope {
    pub(crate) fn compile(binding: &PluginCapabilityBinding) -> Result<Self, AdminError> {
        if binding.client_key_ids.len() > 256
            || binding.account_group_ids.len() > 256
            || binding.provider_ids.len() > 64
            || binding.models.len() > 256
        {
            return Err(AdminError::invalid("插件绑定范围过大"));
        }
        let client_keys: BTreeSet<ClientApiKeyId> = binding
            .client_key_ids
            .iter()
            .map(|key| {
                ClientApiKeyId::new(key.clone())
                    .map_err(|_| AdminError::invalid("插件绑定 Client Key 范围无效"))
            })
            .collect::<Result<_, _>>()?;
        let account_groups: BTreeSet<AccountGroupId> = binding
            .account_group_ids
            .iter()
            .map(|group| {
                AccountGroupId::new(group.clone())
                    .map_err(|_| AdminError::invalid("插件绑定账号组范围无效"))
            })
            .collect::<Result<_, _>>()?;
        let providers: BTreeSet<ProviderKind> = binding
            .provider_ids
            .iter()
            .map(|provider| {
                ProviderKind::new(provider.clone())
                    .map_err(|_| AdminError::invalid("插件绑定 Provider 范围无效"))
            })
            .collect::<Result<_, _>>()?;
        let models: BTreeSet<String> = binding
            .models
            .iter()
            .map(|model| {
                PublicModelId::new(model.clone())
                    .map(|model| model.as_str().to_owned())
                    .map_err(|_| AdminError::invalid("插件绑定模型范围无效"))
            })
            .collect::<Result<_, _>>()?;
        if client_keys.len() != binding.client_key_ids.len()
            || account_groups.len() != binding.account_group_ids.len()
            || providers.len() != binding.provider_ids.len()
            || models.len() != binding.models.len()
        {
            return Err(AdminError::invalid("插件绑定范围重复"));
        }
        Ok(Self {
            client_keys,
            account_groups,
            providers,
            models,
        })
    }

    pub(crate) fn is_global(&self) -> bool {
        self.client_keys.is_empty()
            && self.account_groups.is_empty()
            && self.providers.is_empty()
            && self.models.is_empty()
    }

    pub(crate) fn has_provider_condition(&self) -> bool {
        !self.providers.is_empty()
    }

    /// 静态目录只能继承账号范围，不能丢失请求级 Key 或组条件
    pub(crate) fn matches_catalog(&self, provider: &ProviderKind, model: &str) -> bool {
        self.client_keys.is_empty()
            && self.account_groups.is_empty()
            && self.matches_provider(Some(provider))
            && self.matches_model(Some(model))
    }

    pub(crate) fn matches_observation(&self, observation: &RequestObservation) -> bool {
        self.matches_identity(observation.client_key_id(), observation.account_group_ids())
            && self.matches_provider(observation.provider())
            && self.matches_model(observation.requested_model().map(PublicModelId::as_str))
    }

    pub(crate) fn matches_websocket_observation(
        &self,
        observation: &WebSocketResponseObservation<'_>,
    ) -> bool {
        self.matches_identity(observation.client_key_id(), observation.account_group_ids())
            && self.matches_provider(Some(observation.provider()))
            && self.matches_model(observation.requested_model().map(PublicModelId::as_str))
    }

    pub(crate) fn matches_policy(&self, instance_id: &str, scope: RequestPolicyScope<'_>) -> bool {
        !scope.extensions.contains(instance_id)
            && self.matches_processing(
                scope.client_key_id,
                scope.account_group_ids,
                scope.provider,
                scope.model,
            )
    }

    pub(crate) fn matches_processing(
        &self,
        client_key: &ClientApiKeyId,
        account_groups: &[AccountGroupId],
        provider: Option<&ProviderKind>,
        model: Option<&str>,
    ) -> bool {
        self.matches_identity(client_key, account_groups)
            && self.matches_provider(provider)
            && self.matches_model(model)
    }

    /// 保守判断两个范围能否同时匹配；只有 Key、Provider 或模型的明确不交集可证明互斥
    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        !disjoint_when_both_constrained(&self.client_keys, &other.client_keys)
            && !disjoint_when_both_constrained(&self.providers, &other.providers)
            && !disjoint_when_both_constrained(&self.models, &other.models)
    }

    fn matches_identity(
        &self,
        client_key: &ClientApiKeyId,
        account_groups: &[AccountGroupId],
    ) -> bool {
        (self.client_keys.is_empty() || self.client_keys.contains(client_key))
            && (self.account_groups.is_empty()
                || account_groups
                    .iter()
                    .any(|group| self.account_groups.contains(group)))
    }

    fn matches_provider(&self, provider: Option<&ProviderKind>) -> bool {
        self.providers.is_empty()
            || provider.is_some_and(|provider| self.providers.contains(provider))
    }

    fn matches_model(&self, model: Option<&str>) -> bool {
        self.models.is_empty() || model.is_some_and(|model| self.models.contains(model))
    }
}

fn disjoint_when_both_constrained<T: Ord>(left: &BTreeSet<T>, right: &BTreeSet<T>) -> bool {
    !left.is_empty() && !right.is_empty() && left.is_disjoint(right)
}

pub(crate) struct BoundStage {
    pub(crate) stage: Stage,
    pub(crate) order: i32,
    pub(crate) scope: BindingScope,
}

impl BoundStage {
    pub(crate) fn compile(
        stage: Stage,
        binding: &PluginCapabilityBinding,
    ) -> Result<Self, AdminError> {
        if binding.failure_policy != PluginFailurePolicy::Reject {
            return Err(AdminError::invalid("请求处理绑定的故障策略必须为 reject"));
        }
        let scope = BindingScope::compile(binding)?;
        match stage {
            Stage::Http | Stage::WebSocket | Stage::Service if !scope.is_global() => {
                return Err(AdminError::invalid(
                    "入口和公开服务不能绑定 Key、分组、Provider 或模型条件",
                ));
            }
            Stage::Request | Stage::Routing if scope.has_provider_condition() => {
                return Err(AdminError::invalid(
                    "Provider 尚未冻结的阶段不能绑定 Provider 条件",
                ));
            }
            Stage::Upstream
                if binding
                    .provider_ids
                    .iter()
                    .any(|id| !matches!(id.as_str(), "openai" | "xai")) =>
            {
                return Err(AdminError::invalid("上游适配器只能绑定内置 OpenAI 或 xAI"));
            }
            _ => {}
        }
        Ok(Self {
            stage,
            order: binding.order,
            scope,
        })
    }
}
