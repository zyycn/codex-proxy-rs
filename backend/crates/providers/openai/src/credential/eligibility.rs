//! OpenAI 候选的授权范围、模型目录与原生传输资格

use std::time::SystemTime;

use gateway_core::account::scope::FrozenAccountScope;
use gateway_core::account::{AccountModelAccessMode, ProviderAccount, ProviderAccountId};
use gateway_core::engine::upstream_adapter::UpstreamAdapter;
use gateway_core::routing::ProviderKind;
use gateway_protocol::request::Daybreak;

use super::api_key::ApiKeyProtocol;
use super::catalog::CodexCredentialCatalogSnapshot;
use super::types::CODEX_AUTHENTICATION_KIND_OAUTH;

/// 冻结请求条件与每轮重读的账号、目录分开，等待和重选不扩大授权范围
pub(super) struct CandidateRequirements<'a> {
    pub(super) scope: Option<&'a FrozenAccountScope>,
    pub(super) model: CodexSelectionModel<'a>,
    pub(super) diagnostic: bool,
    pub(super) daybreak: Option<Daybreak>,
    pub(super) native_protocol: NativeProtocol,
    pub(super) requires_websocket: bool,
}

pub(super) enum CandidateRoute {
    Rejected,
    CatalogRejected,
    Adapter,
    Native {
        protocol: Option<ApiKeyProtocol>,
        check_websocket: bool,
    },
}

impl CandidateRequirements<'_> {
    pub(super) fn authorized_accounts(
        &self,
        provider: &ProviderKind,
        mut accounts: Vec<ProviderAccount>,
    ) -> (Vec<ProviderAccount>, usize) {
        let mut model_rejections = 0;
        accounts.retain(|account| {
            if account.provider() != provider
                || (!self.diagnostic && !self.scope.is_some_and(|scope| scope.allows(account.id())))
                || !self.model.allows_account(account)
            {
                return false;
            }
            if self.diagnostic
                || self
                    .scope
                    .is_some_and(|scope| self.model.allows(scope, account.id()))
            {
                return true;
            }
            model_rejections += 1;
            false
        });
        (accounts, model_rejections)
    }

    pub(super) fn route(
        &self,
        account: &ProviderAccount,
        adapter: Option<&dyn UpstreamAdapter>,
        catalog: Option<&CodexCredentialCatalogSnapshot>,
        now: SystemTime,
        pinned_account: Option<&ProviderAccountId>,
    ) -> CandidateRoute {
        if adapter
            .is_some_and(|adapter| !adapter.supports_authentication(account.authentication_kind()))
        {
            return CandidateRoute::Rejected;
        }
        // 白名单只能放行目录外模型，不能授予 Daybreak 或借用其他账号的档位
        if let Some(tier) = self.daybreak
            && (adapter.is_some()
                || !catalog
                    .zip(self.model.model())
                    .is_some_and(|(snapshot, id)| snapshot.supports_daybreak(account, id, tier)))
        {
            return CandidateRoute::CatalogRejected;
        }
        // 受管适配器拥有其上游模型合同，不套用原生目录、传输和模型冷却
        if adapter.is_some() {
            return CandidateRoute::Adapter;
        }
        if self.daybreak.is_none()
            && !self.diagnostic
            && let (CodexSelectionModel::Requested(model), Some(scope), Some(snapshot)) =
                (self.model, self.scope, catalog)
            && snapshot.excludes(account, model, now)
            && !uses_model_allowlist(scope, account.id())
        {
            return CandidateRoute::CatalogRejected;
        }
        let oauth = account.authentication_kind() == CODEX_AUTHENTICATION_KIND_OAUTH;
        let protocol = match self.native_protocol {
            NativeProtocol::Unsupported => return CandidateRoute::Rejected,
            NativeProtocol::Fixed(ApiKeyProtocol::Messages) if oauth => {
                return CandidateRoute::Rejected;
            }
            NativeProtocol::Fixed(protocol) => Some(protocol),
            // OAuth 只做本地计数，API Key 仍须具备 Messages 协议资格
            NativeProtocol::CountTokens if oauth => None,
            NativeProtocol::CountTokens => Some(ApiKeyProtocol::Messages),
            NativeProtocol::Chat => None,
        };
        CandidateRoute::Native {
            protocol,
            check_websocket: self.requires_websocket
                && pinned_account.is_none_or(|id| id == account.id()),
        }
    }
}

pub(super) fn uses_model_allowlist(scope: &FrozenAccountScope, id: &ProviderAccountId) -> bool {
    scope
        .directory()
        .account(id)
        .is_some_and(|account| account.model_access().mode() == AccountModelAccessMode::Allowlist)
}

// 原生资格在账号边界检查，显式插件适配拥有自己的输入协议
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NativeProtocol {
    Fixed(ApiKeyProtocol),
    CountTokens,
    Chat,
    Unsupported,
}

impl NativeProtocol {
    pub(super) fn for_source(protocol: &str) -> Self {
        match protocol {
            gateway_protocol::openai::OPENAI_PROTOCOL => Self::Fixed(ApiKeyProtocol::Responses),
            gateway_protocol::anthropic::ANTHROPIC_PROTOCOL => {
                Self::Fixed(ApiKeyProtocol::Messages)
            }
            "token-count" => Self::CountTokens,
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
    McpDiscovery,
    Media(Option<&'a str>, Option<&'a ProviderAccountId>, MediaAccess),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaAccess {
    OAuth,
    PaidOAuth,
}

impl MediaAccess {
    pub(crate) fn allows(self, account: &ProviderAccount) -> bool {
        account.authentication_kind() == CODEX_AUTHENTICATION_KIND_OAUTH
            && (self == Self::OAuth
                || account
                    .plan_type()
                    .is_some_and(super::types::known_paid_plan))
    }
}

impl<'a> CodexSelectionModel<'a> {
    pub(crate) const fn model(self) -> Option<&'a str> {
        match self {
            Self::Requested(model) | Self::Live(model) => Some(model),
            Self::Image(model) | Self::Search(model) | Self::Media(model, _, _) => model,
            Self::McpDiscovery => None,
        }
    }

    // 兼容上游可以提供 Grok，ChatGPT OAuth 不能因共用 Provider 被选中
    fn requires_api_key(self) -> bool {
        self.model().is_some_and(|model| {
            let model = model.rsplit('/').next().unwrap_or(model);
            model.eq_ignore_ascii_case("grok")
                || model
                    .get(..5)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("grok-"))
        })
    }

    pub(crate) fn allows_account(self, account: &ProviderAccount) -> bool {
        if account.authentication_kind() != CODEX_AUTHENTICATION_KIND_OAUTH {
            // Live、文件与 MCP 绑定 ChatGPT OAuth 身份；API Key 不套用 ChatGPT 套餐资格
            return !matches!(self, Self::Live(_) | Self::Media(..) | Self::McpDiscovery);
        }
        if self.requires_api_key() {
            return false;
        }
        if let Self::Media(_, _, access) = self {
            return access.allows(account);
        }
        // Images 与 Live 只排除明确的 Free，不把未知套餐推断为 Free
        // Images 对齐官方 Codex 的 image_generation_available
        // https://github.com/openai/codex/commit/0a0a9b6c8f
        !(matches!(self, Self::Image(_) | Self::Live(_))
            && account
                .plan_type()
                .is_some_and(|plan| plan.trim().eq_ignore_ascii_case("free")))
    }

    // MCP 和文件操作本身不请求模型，仅对上传时明确绑定的模型应用黑白名单
    pub(crate) fn groups_deny(self, scope: &FrozenAccountScope) -> bool {
        !matches!(self, Self::Media(None, ..) | Self::McpDiscovery)
            && scope.groups_deny_model(self.model())
    }

    pub(crate) fn allows(self, scope: &FrozenAccountScope, account: &ProviderAccountId) -> bool {
        match self {
            Self::Requested(model)
            | Self::Live(model)
            | Self::Image(Some(model))
            | Self::Media(Some(model), _, _)
            | Self::Search(Some(model)) => scope.allows_model(account, model),
            // 缺失、重复或不可解析的模型不能绕过黑白名单；不猜上游默认值
            Self::Image(None) | Self::Search(None) => scope.allows_unidentified_model(account),
            Self::Media(None, ..) | Self::McpDiscovery => scope.allows(account),
        }
    }
}
