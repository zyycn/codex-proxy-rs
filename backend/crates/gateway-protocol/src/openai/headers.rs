//! OpenAI 与 Codex 请求和响应中的身份字段与模型刷新提示

pub(crate) const INSTALLATION_ID_HEADER: &str = "x-codex-installation-id";

/// 整份模型目录的版本提示
pub const MODELS_ETAG_HEADER: &str = "x-models-etag";
/// 本轮所用模型的版本提示
pub const MODEL_ETAG_HEADER: &str = "x-model-etag";

/// Codex 用于核对模型目录或单个模型版本的响应头
#[must_use]
pub fn is_model_refresh_header(name: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case(MODELS_ETAG_HEADER) || name.eq_ignore_ascii_case(MODEL_ETAG_HEADER)
}

/// 下游的托管认证标记、账号与设备完整性信息只属于客户端这一侧
pub(crate) fn is_private_request_header(name: &str) -> bool {
    matches!(
        name,
        "x-openai-authorization"
            | "x-openai-actor-authorization"
            | "chatgpt-account-id"
            | "chatgpt-project-id"
            | "openai-organization"
            | "openai-project"
            | "x-oai-attestation"
            | "x-oai-is"
            | "x-oai-is-update"
    )
}

/// 账号与安装身份不能随上游响应下发给客户端
#[must_use]
pub fn is_private_response_header(name: &str) -> bool {
    let name = name.trim();
    [
        "chatgpt-account-id",
        "chatgpt-organization-id",
        "chatgpt-org-id",
        "chatgpt-project-id",
        "openai-organization",
        "openai-project",
        "x-openai-organization",
        "x-openai-project",
        INSTALLATION_ID_HEADER,
        "x-codex-turn-metadata",
    ]
    .iter()
    .any(|private| name.eq_ignore_ascii_case(private))
}
