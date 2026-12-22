//! 客户端选择与冻结身份，不读取网络或运行时设置

use gateway_admin::ports::provider::{ProviderAdminError, ProviderAdminErrorKind};
use gateway_core::account::OpaqueProviderData;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ClientKind {
    Desktop,
    Cli,
}
impl ClientKind {
    pub(crate) const fn product(self) -> &'static str {
        match self {
            Self::Desktop => "Antigravity Desktop",
            Self::Cli => "Antigravity CLI",
        }
    }
    pub(crate) const fn baseline(self) -> &'static str {
        match self {
            Self::Desktop => "2.37.0",
            Self::Cli => "1.6.1",
        }
    }
    const fn subclient(self) -> &'static str {
        match self {
            Self::Desktop => "hub",
            Self::Cli => "cli",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Platform {
    Macos,
    Linux,
    Windows,
}
impl Platform {
    pub(crate) const fn os_type(self) -> &'static str {
        match self {
            Self::Macos => "darwin",
            Self::Linux => "linux",
            Self::Windows => "windows",
        }
    }
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Macos => "macOS",
            Self::Linux => "Linux",
            Self::Windows => "Windows",
        }
    }
    pub(crate) const fn default_arch(self) -> Architecture {
        match self {
            Self::Macos => Architecture::Arm64,
            _ => Architecture::Amd64,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Architecture {
    Arm64,
    Amd64,
}
impl Architecture {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Arm64 => "arm64",
            Self::Amd64 => "amd64",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum VersionMode {
    Latest,
    Fixed,
}

pub(crate) enum RequestProfileSelection {
    Passthrough { system_prompt: Option<String> },
    Preset(Selection),
}

impl RequestProfileSelection {
    pub(crate) fn parse(value: &OpaqueProviderData) -> Result<Self, ProviderAdminError> {
        let fields = value.expose_to_provider();
        if !fields.contains_key("mode") {
            return Selection::parse(value).map(Self::Preset);
        }
        if fields["mode"] != "passthrough"
            || fields
                .keys()
                .any(|key| !matches!(key.as_str(), "mode" | "systemPrompt"))
        {
            return Err(invalid());
        }
        let system_prompt = match fields.get("systemPrompt") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => {
                validate_system_prompt(text)?;
                (!text.trim().is_empty()).then(|| text.clone())
            }
            _ => return Err(invalid()),
        };
        Ok(Self::Passthrough { system_prompt })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Selection {
    pub(crate) client: ClientKind,
    pub(crate) platform: Platform,
    pub(crate) version_mode: VersionMode,
    pub(crate) client_version: Option<String>,
    pub(crate) arch: Option<Architecture>,
    pub(crate) system_prompt: Option<String>,
}
impl Default for Selection {
    fn default() -> Self {
        Self {
            client: ClientKind::Desktop,
            platform: Platform::Macos,
            version_mode: VersionMode::Latest,
            client_version: None,
            arch: None,
            system_prompt: None,
        }
    }
}
impl Selection {
    pub(crate) fn parse(value: &OpaqueProviderData) -> Result<Self, ProviderAdminError> {
        let mut selection: Self =
            serde_json::from_value(Value::Object(value.expose_to_provider().clone()))
                .map_err(|e| invalid().with_source(e))?;
        if let Some(prompt) = &selection.system_prompt {
            validate_system_prompt(prompt)?;
            if prompt.trim().is_empty() {
                selection.system_prompt = None;
            }
        }
        match (&selection.version_mode, &selection.client_version) {
            (VersionMode::Latest, None) => Ok(selection),
            (VersionMode::Fixed, Some(version)) if valid_version(version) => Ok(selection),
            _ => Err(invalid()),
        }
    }
    pub(crate) fn configuration(&self) -> OpaqueProviderData {
        object(json!(self))
    }
    pub(crate) fn target(&self) -> ReleaseTarget {
        ReleaseTarget {
            client: self.client,
            platform: self.platform,
            arch: self.arch.unwrap_or_else(|| self.platform.default_arch()),
        }
    }
    pub(crate) fn resolve(&self, latest: &str, changelist: Option<u64>) -> ClientProfile {
        let version = self.client_version.as_deref().unwrap_or(latest);
        ClientProfile {
            passthrough: false,
            client: self.client,
            platform: self.platform,
            arch: self.target().arch,
            client_version: version.into(),
            // 固定版本不能借用其他版本制品中的 CL
            changelist: changelist.filter(|cl| version == latest && *cl > 0),
            system_prompt: self
                .system_prompt
                .as_deref()
                .unwrap_or(DEFAULT_SYSTEM_PROMPT)
                .to_owned(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseTarget {
    pub(crate) client: ClientKind,
    pub(crate) platform: Platform,
    pub(crate) arch: Architecture,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ClientProfile {
    #[serde(default)]
    pub(crate) passthrough: bool,
    pub(crate) client: ClientKind,
    pub(crate) platform: Platform,
    pub(crate) arch: Architecture,
    pub(crate) client_version: String,
    changelist: Option<u64>,
    pub(crate) system_prompt: String,
}
impl ClientProfile {
    pub(crate) fn from_frozen(value: &OpaqueProviderData) -> Result<Self, ProviderAdminError> {
        let profile: Self =
            serde_json::from_value(Value::Object(value.expose_to_provider().clone()))
                .map_err(|e| invalid().with_source(e))?;
        if !valid_version(&profile.client_version) || profile.changelist == Some(0) {
            return Err(invalid());
        }
        validate_system_prompt(&profile.system_prompt)?;
        Ok(profile)
    }
    pub(crate) fn frozen(&self) -> OpaqueProviderData {
        object(json!(self))
    }
    pub(crate) fn client_identifier(&self) -> String {
        format!(
            "antigravity/{}/{}",
            self.client.subclient(),
            self.client_version
        )
    }
    pub(crate) fn user_agent(&self) -> String {
        let mut user_agent = format!(
            "{} (aidev_client; os_type={}; arch={}",
            self.client_identifier(),
            self.platform.os_type(),
            self.arch.label()
        );
        if let Some(changelist) = self.changelist {
            user_agent.push_str(&format!("; cl={changelist}"));
        }
        if self.client == ClientKind::Cli {
            // CLI 的个人 OAuth 身份携带此字段；Desktop 的已认证请求未携带
            user_agent.push_str("; auth_method=consumer");
        }
        // datacollection_opt_in=false 属于官方管理员强制关闭遥测的策略，不能由普通遥测开关推导
        user_agent.push(')');
        user_agent
    }
}
pub(crate) fn valid_version(version: &str) -> bool {
    let parts = version.split('.');
    parts.clone().count() == 3
        && parts
            .into_iter()
            .all(|v| !v.is_empty() && v.len() <= 9 && v.bytes().all(|c| c.is_ascii_digit()))
}
pub(crate) fn object(value: Value) -> OpaqueProviderData {
    OpaqueProviderData::new(value.as_object().cloned().unwrap_or_default())
}
fn invalid() -> ProviderAdminError {
    ProviderAdminError::new(ProviderAdminErrorKind::Invalid)
        .with_public_message("Antigravity 客户端配置无效；固定版本须为三段数字")
}

// AGY CLI 1.6.1 个人 OAuth 的默认交互身份，工具和工作区模板由各客户端管理
pub(crate) const DEFAULT_SYSTEM_PROMPT: &str = "You are Antigravity, a powerful agentic AI coding assistant designed by the Google Deepmind team working on Advanced Agentic Coding.\nYou are pair programming with a USER to solve their coding task. The task may require creating a new codebase, modifying or debugging an existing codebase, or simply answering a question.";

fn validate_system_prompt(prompt: &str) -> Result<(), ProviderAdminError> {
    if prompt.len() > 16 * 1024 || prompt.contains('\0') {
        return Err(ProviderAdminError::new(ProviderAdminErrorKind::Invalid)
            .with_public_message("Antigravity 系统提示词不得超过 16 KiB 或包含空字符"));
    }
    Ok(())
}
