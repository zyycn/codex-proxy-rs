//! 可复用的账号出口配置，以及脱敏后的连通性测试结果

use chrono::{DateTime, Utc};
use gateway_core::account::{OutboundProxy, RequestLocation};
use serde::{Deserialize, Serialize};

use super::{PageSize, Revision, account_groups::AccountGroupRef};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountProxySelection {
    Direct,
    Saved(String),
}

/// 账号目录展示代理所需的绑定与出口测试信息
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProxySummary {
    pub name: String,
    pub enabled: bool,
    pub requests_blocked: bool,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub detected_location: Option<DetectedProxyLocation>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub last_test_success: Option<bool>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub exit_ipv4: Option<String>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub exit_ipv6: Option<String>,
    pub location_status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportProxyBinding {
    pub id: String,
    pub proxy: OutboundProxy,
}

#[derive(Debug, Clone)]
pub struct ProxyListQuery {
    pub page: u32,
    pub page_size: PageSize,
    pub search: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyAccountRef {
    pub platform_icon: Option<String>,
    pub upstream: Option<super::upstream_info::ProviderUpstreamInfo>,
    pub id: String,
    pub name: String,
    pub email: Option<String>,
    pub provider_kind: String,
    pub authentication_kind: String,
    pub plan_type: Option<String>,
    pub plan_type_display: Option<String>,
    pub groups: Vec<AccountGroupRef>,
    pub enabled: bool,
}

/// 按代理查询关联账号，分页与搜索均在存储层执行
#[derive(Debug, Clone)]
pub struct ProxyAccountListQuery {
    pub proxy_id: String,
    pub page: u32,
    pub page_size: PageSize,
    pub search: String,
}

#[derive(Debug, Clone)]
pub struct ProxyAccountPage {
    pub items: Vec<ProxyAccountRef>,
    pub total: u64,
    pub page: u32,
    pub page_size: u16,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyTestTarget {
    pub name: String,
    pub url: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyTestTargets {
    #[cfg_attr(feature = "openapi", schema(value_type = u64, minimum = 1))]
    pub revision: Revision,
    pub targets: Vec<ProxyTestTarget>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetProbeResult {
    pub latency_ms: u64,
    #[serde(flatten)]
    pub outcome: TargetProbeOutcome,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TargetProbeOutcome {
    Http {
        status: u16,
        #[serde(rename = "exitIp")]
        #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, required = true))]
        exit_ip: Option<std::net::IpAddr>,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyTestResult {
    pub location: ProxyLocationDetection,
    pub success: bool,
    pub latency_ms: u64,
    pub exit_ip: Option<std::net::IpAddr>,
    pub exit_ipv4: Option<std::net::Ipv4Addr>,
    pub exit_ipv6: Option<std::net::Ipv6Addr>,
    pub message: String,
}

/// 代理禁用时，绑定的内置账号使用部署默认出口或暂停出站
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyDisabledPolicy {
    #[default]
    DeploymentDefault,
    PauseAccounts,
}

impl ProxyDisabledPolicy {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeploymentDefault => "deployment_default",
            Self::PauseAccounts => "pause_accounts",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "deployment_default" => Some(Self::DeploymentDefault),
            "pause_accounts" => Some(Self::PauseAccounts),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProxyRecord {
    pub enabled: bool,
    pub disabled_policy: ProxyDisabledPolicy,
    pub auto_location: bool,
    pub detected_location: Option<DetectedProxyLocation>,
    pub location: Option<gateway_core::account::RequestLocation>,
    pub id: String,
    pub name: String,
    pub proxy: OutboundProxy,
    pub revision: Revision,
    pub account_count: u64,
    pub last_test_at: Option<DateTime<Utc>>,
    pub last_test: Option<ProxyTestResult>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct ProxyPage {
    pub items: Vec<ProxyRecord>,
    pub total: u64,
    pub page: u32,
    pub page_size: u16,
}

#[derive(Debug, Clone)]
pub struct NewProxy {
    pub auto_location: bool,
    /// 由管理用例探测，随配置原子保存，不接受 HTTP 调用方提供结果
    pub test: Option<ProxyTestResult>,
    pub location: Option<gateway_core::account::RequestLocation>,
    pub name: String,
    pub proxy: OutboundProxy,
}

#[derive(Debug, Clone)]
pub struct UpdateProxy {
    /// 省略保留配置，零值取消限制
    pub max_websocket_connections: Option<u32>,
    pub enabled: Option<bool>,
    pub disabled_policy: Option<ProxyDisabledPolicy>,
    pub auto_location: Option<bool>,
    pub test: Option<ProxyTestResult>,
    /// 外层为空保留配置，内层为空恢复全局继承
    pub location: Option<Option<gateway_core::account::RequestLocation>>,
    pub id: String,
    pub revision: Revision,
    pub name: String,
    pub proxy: Option<OutboundProxy>,
}

#[derive(Debug, Clone)]
pub struct ProxyMutation {
    pub config_revision: Revision,
    pub record: ProxyRecord,
}

/// 保存和后续探测是两个独立结果，探测失败不能让已保存的代理被重复添加。
#[derive(Debug)]
pub struct CreatedProxy {
    pub mutation: ProxyMutation,
    pub test: Option<super::BatchResult<ProxyRecord>>,
}

pub const MAX_PROXY_BATCH_SIZE: usize = 100;

#[derive(Debug)]
pub struct DeleteProxy {
    pub id: String,
    pub revision: Revision,
}

#[derive(Debug)]
pub struct TestProxy {
    pub id: String,
    pub revision: Revision,
    pub detect_location: bool,
}

/// 检测失败与连通性分开，双栈冲突不得继续应用旧位置
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum ProxyLocationDetection {
    #[default]
    NotRequested,
    Detected {
        location: RequestLocation,
    },
    Failed {
        message: String,
    },
    Conflict,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedProxyLocation {
    pub location: RequestLocation,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, required = true))]
    pub exit_ipv4: Option<std::net::Ipv4Addr>,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, required = true))]
    pub exit_ipv6: Option<std::net::Ipv6Addr>,
    pub detected_at: DateTime<Utc>,
}

impl ProxyRecord {
    #[must_use]
    pub fn effective_location(&self) -> Option<&RequestLocation> {
        if self.auto_location {
            self.detected_location
                .as_ref()
                .map(|detected| &detected.location)
        } else {
            self.location.as_ref()
        }
    }

    /// 未知出口可暂用上次成功结果，已知出口变化或时区冲突必须撤销旧覆盖
    #[must_use]
    pub fn detected_location_after_test(
        &self,
        result: &ProxyTestResult,
    ) -> Option<DetectedProxyLocation> {
        result.detected_location(self.detected_location.as_ref())
    }
}

impl ProxyTestResult {
    #[must_use]
    pub fn detected_location(
        &self,
        previous: Option<&DetectedProxyLocation>,
    ) -> Option<DetectedProxyLocation> {
        match &self.location {
            ProxyLocationDetection::Detected { location } => Some(DetectedProxyLocation {
                location: location.clone(),
                exit_ipv4: self.exit_ipv4,
                exit_ipv6: self.exit_ipv6,
                detected_at: Utc::now(),
            }),
            ProxyLocationDetection::Failed { .. } => previous.cloned().filter(|old| {
                !self.success
                    || (old.exit_ipv4 == self.exit_ipv4 && old.exit_ipv6 == self.exit_ipv6)
            }),
            ProxyLocationDetection::Conflict => None,
            ProxyLocationDetection::NotRequested => previous.cloned(),
        }
    }
}
