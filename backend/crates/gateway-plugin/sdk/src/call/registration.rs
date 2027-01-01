//! 插件注册只回传规范化的能力声明

use serde::{Deserialize, Serialize};

use crate::Contributions;

/// 握手完成后由宿主读取当前实例实际注册的能力
pub const REGISTER_METHOD: &str = "plugin.register";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Registration {
    #[serde(deserialize_with = "crate::capability::deserialize_contributions")]
    pub contributes: Contributions,
}
