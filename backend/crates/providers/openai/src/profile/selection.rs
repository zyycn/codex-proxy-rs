//! 管理端选择的唯一解析入口；持久化配置与官方发布资料分别管理

use chrono::{DateTime, Utc};
use gateway_core::account::OpaqueProviderData;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{CodexWireProfile, CodexWireProfileState, baseline};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Desktop,
    Cli,
}

/// CLI 共用官方发布版本，但不同入口提供各自的客户端标识和 UA 后缀
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliEntry {
    Tui,
    Exec,
}

impl CliEntry {
    pub const fn originator(self) -> &'static str {
        match self {
            Self::Tui => baseline::TUI_ORIGINATOR,
            Self::Exec => baseline::EXEC_ORIGINATOR,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientPlatform {
    Macos,
    Linux,
    Windows,
}

impl ClientPlatform {
    pub const fn os_type(self) -> &'static str {
        self.default_environment().os_type
    }

    fn default_os_version(self) -> &'static str {
        self.default_environment().os_version
    }

    fn default_arch(self) -> &'static str {
        self.default_environment().arch
    }

    const fn default_environment(self) -> baseline::Environment {
        match self {
            Self::Macos => baseline::MACOS_ENVIRONMENT,
            Self::Linux => baseline::LINUX_ENVIRONMENT,
            Self::Windows => baseline::WINDOWS_ENVIRONMENT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionMode {
    Latest,
    Fixed,
}

/// `latest` 模式允许的最大滞后数量，同时限制发布历史的保留深度
pub const MAX_VERSION_LAG: u32 = 10;

/// 空的可选字段表示使用对应预设参数；Key 覆盖始终是一份完整选择
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientProfileSelection {
    pub client: ClientKind,
    pub platform: ClientPlatform,
    pub version_mode: VersionMode,
    /// `latest` 模式可选：跟随官方发布但滞后 N 个已观察版本。
    pub version_lag: Option<u32>,
    pub cli_entry: Option<CliEntry>,
    pub originator: Option<String>,
    pub os_type: Option<String>,
    pub os_version: Option<String>,
    pub arch: Option<String>,
    pub terminal: Option<String>,
    pub codex_version: Option<String>,
    pub desktop_version: Option<String>,
    pub desktop_build: Option<String>,
}

impl Default for ClientProfileSelection {
    fn default() -> Self {
        Self {
            client: ClientKind::Desktop,
            platform: ClientPlatform::Macos,
            version_mode: VersionMode::Latest,
            version_lag: None,
            cli_entry: None,
            originator: None,
            os_type: None,
            os_version: None,
            arch: None,
            terminal: None,
            codex_version: None,
            desktop_version: None,
            desktop_build: None,
        }
    }
}

impl ClientProfileSelection {
    pub fn parse(document: &OpaqueProviderData) -> Result<Self, ClientProfileError> {
        Self::from_fields(document.expose_to_provider().clone())
    }

    pub(super) fn from_fields(
        fields: serde_json::Map<String, Value>,
    ) -> Result<Self, ClientProfileError> {
        let selection: Self = serde_json::from_value(Value::Object(fields))
            .map_err(|_| ClientProfileError::Invalid)?;
        selection.validate()?;
        Ok(selection)
    }

    pub fn document(&self) -> Result<OpaqueProviderData, ClientProfileError> {
        object(self)
    }

    pub fn architecture(&self) -> &str {
        self.arch.as_deref().unwrap_or(self.platform.default_arch())
    }

    fn default_originator(&self) -> &'static str {
        match self.client {
            ClientKind::Desktop => baseline::DESKTOP_ORIGINATOR,
            ClientKind::Cli => self
                .cli_entry
                .map_or(baseline::CLI_ORIGINATOR, CliEntry::originator),
        }
    }

    pub(super) fn validate(&self) -> Result<(), ClientProfileError> {
        if self.client == ClientKind::Desktop && self.cli_entry.is_some() {
            return Err(ClientProfileError::Invalid);
        }
        for value in [
            self.originator.as_deref(),
            self.os_type.as_deref(),
            self.os_version.as_deref(),
            self.arch.as_deref(),
            self.terminal.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if value.is_empty()
                || value.len() > 128
                || value.trim() != value
                || !value.bytes().all(|byte| (32..=126).contains(&byte))
                || value.contains(['(', ')', ';', '\\'])
            {
                return Err(ClientProfileError::Invalid);
            }
        }
        match self.version_mode {
            VersionMode::Latest
                if self.codex_version.is_some()
                    || self.desktop_version.is_some()
                    || self.desktop_build.is_some() =>
            {
                return Err(ClientProfileError::Invalid);
            }
            // 滞后档位只对 latest 有意义；与 fixed 版本字段同样按混用拒绝。
            VersionMode::Latest => {
                if self
                    .version_lag
                    .is_some_and(|lag| !(1..=MAX_VERSION_LAG).contains(&lag))
                {
                    return Err(ClientProfileError::Invalid);
                }
            }
            VersionMode::Fixed => {
                if self.version_lag.is_some() {
                    return Err(ClientProfileError::Invalid);
                }
                let version = self
                    .codex_version
                    .as_deref()
                    .ok_or(ClientProfileError::Invalid)?;
                if version.len() > 64 || semver::Version::parse(version).is_err() {
                    return Err(ClientProfileError::Invalid);
                }
                if self.client == ClientKind::Desktop {
                    let version = self
                        .desktop_version
                        .as_deref()
                        .ok_or(ClientProfileError::Invalid)?;
                    if version.len() > 64 || !super::numeric_dotted_version(version) {
                        return Err(ClientProfileError::Invalid);
                    }
                    if self.desktop_build.as_deref().is_none_or(|build| {
                        build.len() > 32
                            || build.is_empty()
                            || !build.bytes().all(|byte| byte.is_ascii_digit())
                    }) {
                        return Err(ClientProfileError::Invalid);
                    }
                }
            }
        }
        if self.client == ClientKind::Cli
            && (self.desktop_version.is_some() || self.desktop_build.is_some())
        {
            return Err(ClientProfileError::Invalid);
        }
        Ok(())
    }

    pub fn resolve(
        &self,
        state: &CodexWireProfileState,
    ) -> Result<CodexWireProfile, ClientProfileError> {
        self.validate()?;
        let release = match self.version_mode {
            VersionMode::Latest => {
                let latest = state
                    .client_release(self.client, self.platform, self.architecture())
                    .ok_or(ClientProfileError::ReleaseUnavailable)?;
                // 滞后档位取已观察发布序列的第 N 项；序列不足时回退最旧版本，
                // 滞后配置不能在观察积累期变成请求失败。
                self.version_lag
                    .and_then(|lag| {
                        state.lagged_client_release(
                            self.client,
                            self.platform,
                            self.architecture(),
                            lag,
                        )
                    })
                    .unwrap_or(latest)
            }
            VersionMode::Fixed => ClientRelease {
                codex_version: self
                    .codex_version
                    .clone()
                    .ok_or(ClientProfileError::Invalid)?,
                desktop_version: self.desktop_version.clone(),
                desktop_build: self.desktop_build.clone(),
                chromium_major: None,
                verified_at: None,
            },
        };
        let deployment = state.snapshot();
        let mut profile = CodexWireProfile {
            client_kind: self.client,
            originator: self
                .originator
                .clone()
                .unwrap_or_else(|| self.default_originator().to_owned()),
            codex_version: release.codex_version,
            desktop_version: release.desktop_version.unwrap_or_default(),
            desktop_build: release.desktop_build.unwrap_or_default(),
            // 自定义系统类型可以与预设平台不同，不能借用该包的运行时
            chromium_major: release.chromium_major.filter(|_| {
                self.os_type
                    .as_deref()
                    .is_none_or(|os| os == self.platform.os_type())
            }),
            os_type: self
                .os_type
                .clone()
                .unwrap_or_else(|| self.platform.os_type().to_owned()),
            os_version: self
                .os_version
                .clone()
                .unwrap_or_else(|| self.platform.default_os_version().to_owned()),
            arch: self.architecture().to_owned(),
            terminal: self
                .terminal
                .clone()
                .unwrap_or_else(|| baseline::TERMINAL.to_owned()),
            passthrough: false,
            exact_user_agent: None,
            installation_seed: None,
            residency: deployment.residency,
            account_routing_override: deployment.account_routing_override,
            verified_at: release.verified_at.unwrap_or(DateTime::UNIX_EPOCH),
        };
        if let Some(entry) = self.cli_entry {
            // 入口后缀使用同一次解析得到的 Core 版本，避免版本更新后头部与后缀混用
            // originator 可单独覆盖；入口名与官方 clientInfo.name 的语义保持一致
            profile.exact_user_agent = Some(format!(
                "{} ({}; {})",
                profile.user_agent(),
                entry.originator(),
                profile.codex_version,
            ));
        }
        Ok(profile)
    }
}

/// 一个具体客户端制品的配套版本；自定义值不携带核验时间
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientRelease {
    pub codex_version: String,
    pub desktop_version: Option<String>,
    pub desktop_build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chromium_major: Option<u16>,
    pub verified_at: Option<DateTime<Utc>>,
}

impl ClientRelease {
    /// 版本同一性判断，忽略核验时间；发布历史按版本元组判重。
    pub(super) fn same_identity(&self, other: &ClientRelease) -> bool {
        self.codex_version == other.codex_version
            && self.desktop_version == other.desktop_version
            && self.desktop_build == other.desktop_build
    }
}

impl CodexWireProfileState {
    pub fn preview_selection(
        &self,
        configuration: &OpaqueProviderData,
    ) -> Result<OpaqueProviderData, ClientProfileError> {
        super::identity::RequestProfileSelection::parse(configuration)?.preview(self)
    }

    pub(super) fn preview_preset_selection(
        &self,
        selection: &ClientProfileSelection,
    ) -> Result<OpaqueProviderData, ClientProfileError> {
        let profile = selection.resolve(self)?;
        let status = self.client_release_status(
            selection.client,
            selection.platform,
            selection.architecture(),
        );
        object(&json!({
            "configuration": selection,
            "originator": profile.originator,
            "osType": profile.os_type,
            "osVersion": profile.os_version,
            "arch": profile.arch,
            "terminal": profile.terminal,
            "codexVersion": profile.codex_version,
            "desktopVersion": (profile.client_kind == ClientKind::Desktop).then_some(&profile.desktop_version),
            "desktopBuild": (profile.client_kind == ClientKind::Desktop).then_some(&profile.desktop_build),
            "userAgent": profile.user_agent(),
            "versionSource": if selection.version_mode == VersionMode::Fixed { "custom" } else { "official" },
            "versionLag": selection.version_lag,
            "verifiedAt": (profile.verified_at != DateTime::UNIX_EPOCH).then_some(profile.verified_at),
            "checkedAt": status.0,
            "error": status.1,
        }))
    }

    pub fn selection_options(&self) -> Result<OpaqueProviderData, ClientProfileError> {
        let mut presets = Vec::new();
        for platform in [
            ClientPlatform::Macos,
            ClientPlatform::Linux,
            ClientPlatform::Windows,
        ] {
            for client in [ClientKind::Desktop, ClientKind::Cli] {
                let configuration = ClientProfileSelection {
                    client,
                    platform,
                    cli_entry: (client == ClientKind::Cli && platform == ClientPlatform::Macos)
                        .then_some(CliEntry::Tui),
                    terminal: (client == ClientKind::Cli && platform == ClientPlatform::Macos)
                        .then(|| baseline::MACOS_CLI_TERMINAL.to_owned()),
                    ..ClientProfileSelection::default()
                };
                let available = configuration.resolve(self).is_ok();
                presets.push(json!({
                    "configuration": configuration,
                    "automaticAvailable": available,
                    "reason": (!available).then_some("暂不支持自动更新"),
                    "defaults": { "originator": configuration.default_originator(), "osType": platform.os_type(), "osVersion": platform.default_os_version(), "arch": platform.default_arch(), "terminal": baseline::TERMINAL },
                }));
            }
        }
        object(&json!({
            "presets": presets,
            "passthroughConfiguration": {"mode":"passthrough"},
            "maxVersionLag": MAX_VERSION_LAG,
            "recognizedUserAgentPrefixes": super::identity::USER_AGENT_PRODUCTS.map(|product| format!("{product}/")),
        }))
    }
}

pub(crate) fn object(value: &impl Serialize) -> Result<OpaqueProviderData, ClientProfileError> {
    match serde_json::to_value(value).map_err(|_| ClientProfileError::Invalid)? {
        Value::Object(fields) => Ok(OpaqueProviderData::new(fields)),
        _ => Err(ClientProfileError::Invalid),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientProfileError {
    #[error("客户端身份字段或版本组合不合法")]
    Invalid,
    #[error("安装身份种子必须是带连字符的 UUID")]
    InvalidInstallationSeed,
    #[error("User-Agent 必须是 1 至 4096 字节的单行 ASCII 文本，且首尾不能含空白")]
    InvalidUserAgent,
    #[error("无法识别 User-Agent，请补充 originator 和有效的 Core version")]
    CompanionHeadersRequired,
    #[error("originator 或 Core version 与 User-Agent 不一致")]
    CompanionHeadersConflict,
    #[error("此客户端、平台与架构尚无已核验发布版本，请选择固定版本或稍后重试")]
    ReleaseUnavailable,
}
