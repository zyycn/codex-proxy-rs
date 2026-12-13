//! OpenAI 请求的账号认证、套餐与模型权限资格

use gateway_core::account::scope::FrozenAccountScope;
use gateway_core::account::{ProviderAccount, ProviderAccountId};

use super::api_key::ApiKeyProtocol;
use super::types::CODEX_AUTHENTICATION_KIND_OAUTH;

// 原生资格在账号边界检查，显式插件适配拥有自己的输入协议
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NativeProtocol {
    Fixed(ApiKeyProtocol),
    Chat,
    Unsupported,
}

impl NativeProtocol {
    pub(super) fn for_source(protocol: &str) -> Self {
        match protocol {
            gateway_protocol::openai::OPENAI_PROTOCOL => Self::Fixed(ApiKeyProtocol::Responses),
            gateway_protocol::anthropic::ANTHROPIC_PROTOCOL | "token-count" => {
                Self::Fixed(ApiKeyProtocol::Messages)
            }
            gateway_protocol::chat_completions::CHAT_PROTOCOL => Self::Chat,
            _ => Self::Unsupported,
        }
    }
}

/// 选号使用的模型与端点类别，原生 Images 和 Search 允许模型未知
#[derive(Clone, Copy)]
pub(crate) enum CodexSelectionModel<'a> {
    Search(Option<&'a str>),
    Requested(&'a str),
    Image(Option<&'a str>),
    Live(&'a str),
}

impl<'a> CodexSelectionModel<'a> {
    pub(crate) const fn model(self) -> Option<&'a str> {
        match self {
            Self::Requested(model) | Self::Live(model) => Some(model),
            Self::Image(model) | Self::Search(model) => model,
        }
    }

    // 兼容上游可以提供 Grok，ChatGPT OAuth 和 SIWC 不能因共用 Provider 被选中
    pub(super) fn requires_api_key(self) -> bool {
        self.model().is_some_and(|model| {
            let model = model.rsplit('/').next().unwrap_or(model);
            model.eq_ignore_ascii_case("grok")
                || model
                    .get(..5)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("grok-"))
        })
    }

    pub(crate) fn allows_account(self, account: &ProviderAccount) -> bool {
        if account.authentication_kind() == super::SIWC && !matches!(self, Self::Requested(_)) {
            return false;
        }
        if account.authentication_kind() != CODEX_AUTHENTICATION_KIND_OAUTH
            && account.authentication_kind() != super::SIWC
        {
            // Live 绑定 ChatGPT OAuth 身份；API Key 不套用 ChatGPT 套餐资格
            return !matches!(self, Self::Live(_));
        }
        if self.requires_api_key() {
            return false;
        }
        // Images 与 Live 只排除明确的 Free，不把未知套餐推断为 Free
        // Images 对齐官方 Codex 的 image_generation_available
        // https://github.com/openai/codex/commit/0a0a9b6c8f
        !(matches!(self, Self::Image(_) | Self::Live(_))
            && account
                .plan_type()
                .is_some_and(|plan| plan.trim().eq_ignore_ascii_case("free")))
    }

    pub(crate) fn allows(self, scope: &FrozenAccountScope, account: &ProviderAccountId) -> bool {
        match self {
            Self::Requested(model)
            | Self::Live(model)
            | Self::Image(Some(model))
            | Self::Search(Some(model)) => scope.allows_model(account, model),
            // 缺失、重复或不可解析的模型不能绕过黑白名单；不猜上游默认值
            Self::Image(None) | Self::Search(None) => scope.allows_unidentified_model(account),
        }
    }
}
