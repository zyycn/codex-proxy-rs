//! 请求明细的有界筛选与稳定顺序分页

use super::UsageRecord;
use serde::{Deserialize, Serialize};

/// 按请求记录保存的来源和归属筛选，不依赖当前注册表
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderScope {
    /// 仅明确归属内置平台的请求和聚合贡献
    #[default]
    Builtin,
    /// 仅执行时记录了指定插件实例的请求
    PluginInstance(String),
    /// 指定平台的请求和聚合贡献
    Provider(String),
    /// 全部请求和聚合贡献，包括未选定平台的网关错误和无平台归属的贡献
    All,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetUsageRecord {
    pub id: String,
    pub scope: Option<ProviderScope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageRecordFilter {
    pub start_ms: i64,
    pub end_ms: i64,
    /// 未指定时，Provider 插件按本实例查询，其他插件按全部查询
    pub scope: Option<ProviderScope>,
    pub provider: Option<String>,
    pub provider_operation: Option<String>,
    pub model: Option<String>,
    pub account_ref: Option<String>,
    pub client_key_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListUsageRecords {
    pub filter: UsageRecordFilter,
    pub cursor: Option<String>,
    pub limit: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageRecordPage {
    pub items: Vec<UsageRecord>,
    pub next_cursor: Option<String>,
}
