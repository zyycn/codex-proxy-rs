//! 内置与插件 Provider 身份，账号与路由共同使用

use crate::validation::{IdentifierError, validate_text};
use std::fmt;

/// 跨账号、路由和计量稳定的 Provider 标识
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct ProviderKind(String);

impl<'de> serde::Deserialize<'de> for ProviderKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(<String as serde::Deserialize>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

impl ProviderKind {
    /// 校验 Provider slug
    pub fn new(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        validate_text(&value, 64, true, None)?;
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 平台停用或卸载后，账号仍属于插件命名空间
    #[must_use]
    pub fn is_plugin(&self) -> bool {
        Self::plugin_namespace(self.as_str())
    }

    pub(crate) fn plugin_namespace(value: &str) -> bool {
        value
            .as_bytes()
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"p-"))
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}
