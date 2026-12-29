//! 各官方调用链的请求头契约；版本与平台信息统一来自运行时画像快照

use gateway_protocol::openai::{
    CodexGuardianRole, X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER,
    X_OPENAI_MEMGEN_REQUEST_HEADER,
};
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT,
};

use super::client::{
    CodexBackendClient, CodexClientResult, CodexRequestContext, OpenAiUpstreamProtocol,
    openai_subagent_from_metadata,
};
use super::protocol::responses::CodexResponsesRequest;
use crate::profile::{CodexWireProfile, selection::ClientKind};

pub(super) enum AccountEndpoint {
    Usage,
    ResetCredits,
    Profile,
    Subscription,
    Devices,
}

impl CodexResponsesRequest {
    /// Chat 转换与预热不消费这些字段，原生 Responses 则由调用方决定是否省略
    pub(crate) fn apply_response_exclusion_defaults(&mut self) {
        self.passthrough_headers
            .entry("x-codex-exclude")
            .or_insert(HeaderValue::from_static("tools,usage.attribution"));
        self.passthrough_headers
            .entry("x-codex-exclude-stream-fields")
            .or_insert(HeaderValue::from_static(
                "delta.sequence_number,reasoning.added.encrypted_content",
            ));
    }
}

/// 地域和账号路由由 OpenAI 运行设置接管
pub(super) fn is_managed_identity_header(name: &str) -> bool {
    gateway_protocol::request::is_client_identity_header(name)
        || matches!(
            name,
            "x-openai-internal-codex-residency" | "x-openai-account-routing-override"
        )
}

/// 构造 Codex Core 为模型请求设置的稳定身份请求头
pub fn build_codex_model_headers(
    profile: &CodexWireProfile,
    authorization: &str,
    account_id: Option<&str>,
) -> CodexClientResult<HeaderMap> {
    let mut headers = build_codex_profile_headers(profile)?;
    if !profile.passthrough {
        headers.insert(
            HeaderName::from_static("version"),
            HeaderValue::from_str(&profile.codex_version)?,
        );
    }
    headers.insert(AUTHORIZATION, HeaderValue::from_str(authorization)?);
    insert_optional_header(&mut headers, "chatgpt-account-id", account_id)?;
    Ok(headers)
}

/// 客户端身份头供模型接口和服务端认证请求共用，不携带账号凭据
pub fn build_codex_profile_headers(profile: &CodexWireProfile) -> CodexClientResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    if !profile.passthrough {
        headers.insert(
            HeaderName::from_static("originator"),
            HeaderValue::from_str(&profile.originator)?,
        );
        headers.insert(USER_AGENT, HeaderValue::from_str(&profile.user_agent())?);
    }
    apply_routing_headers(&mut headers, profile)?;
    Ok(headers)
}

pub(super) fn apply_routing_headers(
    headers: &mut HeaderMap,
    profile: &CodexWireProfile,
) -> CodexClientResult<()> {
    insert_optional_header(
        headers,
        "x-openai-internal-codex-residency",
        profile.residency.as_deref(),
    )?;
    insert_optional_header(
        headers,
        "x-openai-account-routing-override",
        profile.account_routing_override.as_deref(),
    )
}

/// Core backend-client 的账号请求：不携带模型版本或 originator
pub fn build_codex_account_headers(
    profile: &CodexWireProfile,
    authorization: &str,
    account_id: Option<&str>,
) -> CodexClientResult<HeaderMap> {
    account_headers(&profile.user_agent(), authorization, account_id)
}

fn account_headers(
    user_agent: &str,
    authorization: &str,
    account_id: Option<&str>,
) -> CodexClientResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_str(user_agent)?);
    headers.insert(AUTHORIZATION, HeaderValue::from_str(authorization)?);
    insert_optional_header(&mut headers, "chatgpt-account-id", account_id)?;
    Ok(headers)
}

/// 桌面下载的账号身份，完整性凭据须由认证主体持有，不能借用下游客户端的值
pub fn build_codex_download_headers(
    profile: &CodexWireProfile,
    authorization: &str,
    account_id: Option<&str>,
) -> CodexClientResult<HeaderMap> {
    let mut headers = account_headers(&profile.desktop_user_agent(), authorization, account_id)?;
    headers.insert("originator", HeaderValue::from_str(&profile.originator)?);
    Ok(headers)
}

/// 对应宿主 performDesktopFetch，WebView 业务头由调用方按入口追加
fn desktop_fetch_headers(
    profile: &CodexWireProfile,
    context: CodexRequestContext<'_>,
) -> CodexClientResult<HeaderMap> {
    let Some(browser) = profile.desktop_browser_identity() else {
        return build_codex_download_headers(profile, context.authorization, context.account_id);
    };
    let mut headers = account_headers(
        &browser.user_agent,
        context.authorization,
        context.account_id,
    )?;
    headers.insert("originator", HeaderValue::from_str(&profile.originator)?);
    headers.insert(
        "sec-ch-ua",
        HeaderValue::from_str(&format!(r#""Chromium";v="{}""#, browser.chromium_major))?,
    );
    headers.insert("sec-ch-ua-mobile", HeaderValue::from_static("?0"));
    headers.insert(
        "sec-ch-ua-platform",
        HeaderValue::from_str(&format!(r#""{}""#, browser.platform))?,
    );
    Ok(headers)
}

/// Desktop 的 CodexRequest 经宿主转发，Attach-Auth 等 IPC 指令不进入 HTTP 请求
fn desktop_webview_headers(
    profile: &CodexWireProfile,
    context: CodexRequestContext<'_>,
    endpoint: AccountEndpoint,
) -> CodexClientResult<HeaderMap> {
    let mut headers = desktop_fetch_headers(profile, context)?;
    headers.insert(
        "x-openai-web-frontend",
        HeaderValue::from_static("codex_webview"),
    );
    headers.insert(
        "x-openai-codex-window-type",
        HeaderValue::from_static("electron"),
    );
    headers.insert("oai-language", HeaderValue::from_static("en"));
    insert_optional_header(&mut headers, "oai-did", context.installation_id)?;
    if !profile.desktop_version.is_empty() {
        headers.insert(
            "x-openai-codex-desktop-version",
            HeaderValue::from_str(&profile.desktop_version)?,
        );
        if profile.desktop_version != "0.0.0" {
            headers.insert(
                "x-openai-codex-desktop-build-flavor",
                HeaderValue::from_static("prod"),
            );
        }
    }
    if matches!(endpoint, AccountEndpoint::Usage) {
        headers.insert("oai-app-brand", HeaderValue::from_static("chatgpt"));
        headers.insert(
            "x-openai-codex-pricing-chooser",
            HeaderValue::from_static("1"),
        );
    }
    Ok(headers)
}

impl CodexBackendClient {
    pub(super) fn model_request_headers(
        &self,
        profile: &CodexWireProfile,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<HeaderMap> {
        // Responses 共用客户端画像，只有 OAuth 携带账号身份和 Cookie
        let (account_id, cookie_header) = match self.protocol {
            OpenAiUpstreamProtocol::Codex => (context.account_id, context.cookie_header),
            OpenAiUpstreamProtocol::ResponsesApi => (None, None),
            OpenAiUpstreamProtocol::MessagesApi => {
                let mut headers = HeaderMap::new();
                let api_key = context
                    .authorization
                    .strip_prefix("Bearer ")
                    .unwrap_or(context.authorization);
                headers.insert("x-api-key", HeaderValue::from_str(api_key)?);
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
                return Ok(headers);
            }
        };
        let headers = build_codex_model_headers(profile, context.authorization, account_id)?;
        self.with_account_headers(headers, cookie_header)
    }

    pub(super) fn account_request_headers(
        &self,
        endpoint: AccountEndpoint,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<HeaderMap> {
        let profile = self.profile.snapshot();
        // 登录设备只有 Desktop 调用链，其他账号接口跟随全局客户端身份
        let headers = if profile.client_kind == ClientKind::Desktop
            || matches!(endpoint, AccountEndpoint::Devices)
        {
            desktop_webview_headers(&profile, context, endpoint)?
        } else {
            build_codex_account_headers(&profile, context.authorization, context.account_id)?
        };
        self.with_account_headers(headers, context.cookie_header)
    }

    /// Desktop 单文件听写由宿主直接上传，不经过带对话上下文的 WebView 请求构造器
    pub(super) fn transcription_request_headers(
        &self,
        profile: &CodexWireProfile,
        context: CodexRequestContext<'_>,
        passthrough: &HeaderMap,
    ) -> CodexClientResult<HeaderMap> {
        let mut headers = if profile.passthrough {
            self.model_request_headers(profile, context)?
        } else {
            let mut headers = match profile.client_kind {
                ClientKind::Desktop => desktop_fetch_headers(profile, context)?,
                ClientKind::Cli => {
                    build_codex_account_headers(profile, context.authorization, context.account_id)?
                }
            };
            apply_routing_headers(&mut headers, profile)?;
            self.with_account_headers(headers, context.cookie_header)?
        };
        append_filtered_headers(&mut headers, passthrough, profile, |name| {
            // 不将客户端的宿主指令、设备标识或会话听写字段带入账号请求
            !matches!(
                name,
                "x-openai-attach-auth"
                    | "x-openai-expected-account-id"
                    | "oai-did"
                    | "x-openai-web-frontend"
                    | "x-openai-codex-window-type"
                    | "x-openai-codex-desktop-version"
                    | "x-openai-codex-desktop-build-flavor"
                    | "oai-language"
                    | "x-openai-fedramp"
            )
        });
        Ok(headers)
    }

    pub(super) fn with_account_headers(
        &self,
        mut headers: HeaderMap,
        cookie_header: Option<&str>,
    ) -> CodexClientResult<HeaderMap> {
        if self.fedramp_routing {
            headers.insert("x-openai-fedramp", HeaderValue::from_static("true"));
        }
        insert_optional_header(&mut headers, "cookie", cookie_header)?;
        Ok(headers)
    }

    pub(super) fn uses_core_response_header_order(&self, profile: &CodexWireProfile) -> bool {
        self.protocol == OpenAiUpstreamProtocol::Codex && !profile.passthrough
    }

    pub(super) fn request_headers_for_http_response(
        &self,
        profile: &CodexWireProfile,
        request: &CodexResponsesRequest,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<HeaderMap> {
        let mut headers = self.response_headers(profile, request, context)?;
        self.append_middleware_headers(&mut headers)?;
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        insert_optional_protocol_header(
            &mut headers,
            X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER,
            request.responses_lite.as_deref(),
        );
        Ok(headers)
    }

    pub(super) fn request_headers_for_websocket_response(
        &self,
        profile: &CodexWireProfile,
        request: &CodexResponsesRequest,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<HeaderMap> {
        let mut headers = self.response_headers(profile, request, context)?;
        // WebSocket 逐帧回传轮次状态，握手不能把某一轮的 token 绑定到整条连接
        headers.remove("x-codex-turn-state");
        self.append_middleware_headers(&mut headers)?;
        headers.insert(
            HeaderName::from_static("openai-beta"),
            HeaderValue::from_static("responses_websockets=2026-02-06"),
        );
        Ok(headers)
    }

    /// HTTP 和 WS 共用的 Core 会话字段；传输专属字段由各自入口生成
    fn response_headers(
        &self,
        profile: &CodexWireProfile,
        request: &CodexResponsesRequest,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<HeaderMap> {
        let mut headers = self.model_request_headers(profile, context)?;
        headers.insert(
            HeaderName::from_static("x-client-request-id"),
            HeaderValue::from_str(context.request_id)?,
        );
        insert_optional_protocol_header(
            &mut headers,
            "x-client-request-id",
            context
                .client_request_id
                .or(context.thread_id)
                .or(context.session_id),
        );
        for (name, value) in [
            ("session-id", context.session_id),
            ("thread-id", context.thread_id),
            ("x-codex-window-id", context.codex_window_id),
            ("x-codex-turn-state", context.turn_state),
            ("x-codex-turn-metadata", context.turn_metadata),
            ("x-codex-parent-thread-id", context.parent_thread_id),
            (
                X_OPENAI_MEMGEN_REQUEST_HEADER,
                request.memgen_request.as_deref(),
            ),
        ] {
            insert_optional_protocol_header(&mut headers, name, value);
        }
        if let Some(subagent) = openai_subagent_from_metadata(request.client_metadata()) {
            insert_optional_protocol_header(&mut headers, "x-openai-subagent", Some(&subagent));
        }
        let guardian = request.effective_guardian_role(&self.middleware_headers);
        if !guardian.is_some_and(CodexGuardianRole::uses_sampler_transport)
            && !context.authorization.is_empty()
            && let Some(id) = context.installation_id.filter(|id| !id.is_empty())
            && let Ok(mut value) = HeaderValue::from_str(id)
        {
            value.set_sensitive(true);
            headers.insert("x-codex-installation-id", value);
        }
        if let Some(role) = guardian.filter(|_| self.protocol == OpenAiUpstreamProtocol::Codex) {
            insert_optional_protocol_header(&mut headers, "x-codex-guardian", role.header());
        } else {
            let routing_hint = match request.service_tier() {
                Some(tier) => format!("model={};tier={tier}", request.model()),
                None => format!("model={}", request.model()),
            };
            insert_optional_protocol_header(
                &mut headers,
                "x-codex-routing-hint",
                Some(&routing_hint),
            );
        }
        append_passthrough_headers(&mut headers, &request.passthrough_headers, profile);
        Ok(headers)
    }

    pub(super) fn append_middleware_headers(
        &self,
        headers: &mut HeaderMap,
    ) -> CodexClientResult<()> {
        let mut replaced = std::collections::HashSet::new();
        for header in &self.middleware_headers {
            let name = HeaderName::from_bytes(header.name().as_bytes())?;
            // 宿主画像和账号鉴权先形成基线；插件首次写入同名头时替换，随后保留多值
            if replaced.insert(name.clone()) {
                headers.remove(&name);
            }
            headers.append(name, HeaderValue::from_bytes(header.value())?);
        }
        Ok(())
    }
}

// OAuth 账号声明 FedRAMP 时，由选中凭据独占这个头；普通账号允许客户端多值透传
pub(super) fn is_managed_model_header(
    name: &HeaderName,
    fedramp_routing: bool,
    profile: &CodexWireProfile,
) -> bool {
    is_managed_identity_header(name.as_str())
        || (!profile.passthrough
            && matches!(name.as_str(), "originator" | "user-agent" | "version"))
        || (fedramp_routing && name == "x-openai-fedramp")
}

pub(super) fn append_passthrough_headers(
    headers: &mut HeaderMap,
    passthrough: &HeaderMap,
    profile: &CodexWireProfile,
) {
    append_filtered_headers(headers, passthrough, profile, |_| true);
}

fn append_filtered_headers(
    headers: &mut HeaderMap,
    passthrough: &HeaderMap,
    profile: &CodexWireProfile,
    allowed: impl Fn(&str) -> bool,
) {
    let fedramp_routing = headers.contains_key("x-openai-fedramp");
    for name in passthrough.keys() {
        // 透传画像与业务扩展头保留原始多值字节，账号及传输字段仍由网关生成
        if !allowed(name.as_str())
            || is_managed_model_header(name, fedramp_routing, profile)
            || matches!(
                name.as_str(),
                "openai-beta"
                    | "accept"
                    | "content-type"
                    | "content-encoding"
                    | "x-codex-routing-hint"
                    | X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER
            )
        {
            continue;
        }
        headers.remove(name);
        for value in passthrough.get_all(name) {
            headers.append(name.clone(), value.clone());
        }
    }
}

pub(super) fn insert_optional_header(
    headers: &mut HeaderMap,
    name: &'static str,
    value: Option<&str>,
) -> CodexClientResult<()> {
    let Some(value) = value else {
        return Ok(());
    };
    headers.insert(HeaderName::from_static(name), HeaderValue::from_str(value)?);
    Ok(())
}

/// 尽力投影客户端协议值；无法表示为 HTTP header 时保留正文并跳过投影
pub(super) fn insert_optional_protocol_header(
    headers: &mut HeaderMap,
    name: &'static str,
    value: Option<&str>,
) {
    let Some(value) = value.and_then(|value| HeaderValue::from_str(value).ok()) else {
        return;
    };
    headers.insert(HeaderName::from_static(name), value);
}

/// 按 Core 的 Provider、轮次、会话、正文、认证和客户端默认头顺序组装
pub(super) fn core_http_response_headers(headers: &HeaderMap) -> HeaderMap {
    const ORDER: &[&str] = &[
        "version",
        "x-openai-account-routing-override",
        "x-codex-exclude-stream-fields",
        "x-codex-exclude",
        "x-codex-beta-features",
        "x-codex-turn-state",
        "x-codex-window-id",
        "x-codex-turn-metadata",
        "x-codex-parent-thread-id",
        "x-openai-subagent",
        X_OPENAI_MEMGEN_REQUEST_HEADER,
        "x-oai-attestation",
        X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER,
        "x-codex-routing-hint",
        "x-codex-guardian",
        "x-codex-installation-id",
        "x-client-request-id",
        "session-id",
        "thread-id",
        "accept",
        "content-encoding",
        "content-type",
        "authorization",
        "chatgpt-account-id",
        "x-openai-fedramp",
        "originator",
        "user-agent",
        "x-openai-internal-codex-residency",
        "cookie",
    ];
    let mut ordered = HeaderMap::with_capacity(headers.keys_len());
    for &name in ORDER {
        for value in headers.get_all(name) {
            ordered.append(name, value.clone());
        }
    }
    // 扩展头保持原有顺序和多值字节，不经过字符串转换
    for name in headers.keys() {
        if !ordered.contains_key(name) {
            for value in headers.get_all(name) {
                ordered.append(name.clone(), value.clone());
            }
        }
    }
    ordered
}

fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        // tungstenite 的 opening serializer 只接受可 `to_str()` 的值；逐条跳过
        // 无法构造的头，不能让一个扩展头中断业务 payload
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
        })
        .collect()
}

pub(crate) fn websocket_header_pairs(
    headers: &HeaderMap,
    core_responses: bool,
) -> Vec<(String, String)> {
    let mut pairs = header_pairs(headers);
    // WebSocket opening 的 HeaderMap 先由业务头构造，再被 tungstenite 插入协议头；
    // 这里复现官方 HeaderMap 交给 tungstenite 时的迭代顺序，最终序列化后的
    // 线级顺序由 fingerprint 测试锁定
    // 未知扩展头仍保持相对顺序
    pairs.sort_by_key(|(name, _)| websocket_header_order(name, core_responses));
    pairs
}

fn websocket_header_order(name: &str, core_responses: bool) -> usize {
    const OFFICIAL_INSERTION_ORDER: &[&str] = &[
        "version",
        "x-codex-exclude-stream-fields",
        "x-codex-exclude",
        "x-codex-beta-features",
        "x-client-request-id",
        "session-id",
        "thread-id",
        "x-codex-window-id",
        "x-codex-turn-metadata",
        "x-codex-routing-hint",
        "openai-beta",
        "x-responsesapi-include-timing-metrics",
        "x-codex-installation-id",
        "originator",
        "user-agent",
        "authorization",
        "chatgpt-account-id",
    ];
    // API Key、透传画像和 Live 仍按扩展头处理排除字段
    if !core_responses && matches!(name, "x-codex-exclude-stream-fields" | "x-codex-exclude") {
        return OFFICIAL_INSERTION_ORDER.len();
    }
    OFFICIAL_INSERTION_ORDER
        .iter()
        .position(|candidate| name.eq_ignore_ascii_case(candidate))
        .unwrap_or(OFFICIAL_INSERTION_ORDER.len())
}
