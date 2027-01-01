//! 宿主传入的调用主体，决定默认查询范围和写入审计身份

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum UsageActor {
    Admin {
        subject: String,
    },
    Plugin {
        publisher: String,
        name: String,
        instance_id: String,
        provider_id: Option<String>,
    },
    System,
}

impl UsageActor {
    #[must_use]
    pub fn default_scope(&self) -> super::ProviderScope {
        match self {
            Self::Plugin {
                instance_id,
                provider_id: Some(_),
                ..
            } => super::ProviderScope::PluginInstance(instance_id.clone()),
            _ => super::ProviderScope::All,
        }
    }

    pub fn apply_read_scope(&self, filter: &mut super::UsageRecordFilter) {
        let scope = filter.scope.get_or_insert_with(|| self.default_scope());
        // 本实例的平台在启用时即固定。保留实例条件，同时利用平台时间索引分页。
        if filter.provider.is_none()
            && let Self::Plugin {
                instance_id,
                provider_id: Some(provider),
                ..
            } = self
            && let super::ProviderScope::PluginInstance(id) = scope
            && id == instance_id
        {
            filter.provider = Some(provider.clone());
        }
    }
}

impl super::UsageRecordChange {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Put { id, .. } | Self::Update { id, .. } | Self::Delete { id } => id,
        }
    }
}
