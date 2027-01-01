//! 账号、请求与路由共同使用的平台、模型和发布代次标识

use crate::validation::{IdentifierError, validate_text};
use std::{fmt, sync::Arc};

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

/// 客户端请求中的模型名称
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct PublicModelId(String);

impl<'de> serde::Deserialize<'de> for PublicModelId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(<String as serde::Deserialize>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

impl PublicModelId {
    pub fn new(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        validate_text(&value, 256, true, None)?;
        Ok(Self(value))
    }

    /// 从客户端 OpenAI wire 读取模型名
    ///
    /// 该值只作为路由查询键；具体模型字符串能否被上游接受由 Provider 决定，
    /// 因而不能把内部标识长度或控制字符规则当作入站 schema gate
    ///
    /// # Errors
    ///
    /// 空模型名无法参与路由时返回错误
    pub fn from_client_wire(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        if value.is_empty() {
            return Err(IdentifierError::Empty);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 已卸载平台的限定名同样保留，禁止作为内置平台未知型号透传
    #[must_use]
    pub fn is_plugin_qualified(&self) -> bool {
        Self::qualified(self.as_str())
    }

    /// 映射目标在解析前也要按公开模型名判断是否属于插件命名空间
    #[must_use]
    pub fn qualified(name: &str) -> bool {
        ProviderKind::plugin_namespace(name) && name.contains('/')
    }
}

impl std::borrow::Borrow<str> for PublicModelId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for PublicModelId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Provider 实际接收的模型名称
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct UpstreamModelId(String);

impl<'de> serde::Deserialize<'de> for UpstreamModelId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(<String as serde::Deserialize>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

impl UpstreamModelId {
    pub fn new(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        validate_text(&value, 256, true, None)?;
        Ok(Self(value))
    }

    /// 从未命中显式映射的客户端模型名构造同名上游模型
    ///
    /// 目录和配置仍使用 [`Self::new`] 的内部标识约束；客户端 wire 只要求非空，
    /// 具体模型字符串是否可用由绑定 Provider 决定
    pub fn from_client_wire(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        if value.is_empty() {
            return Err(IdentifierError::Empty);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for UpstreamModelId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::borrow::Borrow<str> for UpstreamModelId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/// 目录、端点和执行器共同引用的发布代次
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExtensionSetId(Arc<str>);

impl ExtensionSetId {
    pub fn new(value: String) -> Result<Self, ExtensionPreparationError> {
        if value.is_empty()
            || value.len() > 128
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        {
            return Err(ExtensionPreparationError);
        }
        Ok(Self(value.into()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("extension preparation is unavailable")]
pub struct ExtensionPreparationError;
