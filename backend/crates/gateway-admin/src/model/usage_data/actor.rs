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
        is_provider: bool,
    },
    System,
}

impl UsageActor {
    #[must_use]
    pub fn default_scope(&self) -> super::ProviderScope {
        match self {
            Self::Plugin {
                instance_id,
                is_provider: true,
                ..
            } => super::ProviderScope::PluginInstance(instance_id.clone()),
            _ => super::ProviderScope::All,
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
