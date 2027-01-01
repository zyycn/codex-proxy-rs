//! 协议无关的业务 operation
//!
//! 这里只保留网关需要解释、路由或结算的稳定语义
//! 协议 adapter 无法写入
//! wire body 与连接级事实随 [`ProtocolPayload`] 或 [`RawJsonPayload`] 不透明传递，
//! 纯协议事实由协议层解析，私有字段与会话由对应 Provider 解释

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, Weak};

use bytes::Bytes;
use futures::stream::BoxStream;
use gateway_protocol::request::{Daybreak, RequestFacts, StringDigests, request_facts};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::identity::{ExtensionSetId, ProviderKind, PublicModelId, UpstreamModelId};
use crate::validation::{OperationError, validate_text};

/// 网关支持的稳定 operation 分类
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum OperationKind {
    /// 文本、多模态和工具生成
    Generate,
    /// 图像生成
    GenerateImage,
    /// Provider 原生 standalone search
    Search,
    /// 使用目标模型的真实 tokenizer 计数，不允许 Core 估算
    CountTokens,
    /// 内置平台固定 HTTP 操作或独立平台注册的通用端点
    ProviderHttp,
}

impl OperationKind {
    /// 返回注册表和持久化使用的稳定名称
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Generate => "generate",
            Self::GenerateImage => "generate_image",
            Self::Search => "search",
            Self::CountTokens => "count_tokens",
            Self::ProviderHttp => "provider_http",
        }
    }
}

/// Router 理解的稳定能力
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Feature {
    /// Tool calling
    Tools,
    /// 图像输入
    Vision,
    /// 推理控制或推理输出
    Reasoning,
    /// JSON Schema 输出
    JsonSchema,
    /// Provider 原生延续
    NativeContinuation,
    /// 只能由声明对应原生档位的 Provider 执行
    Daybreak(Daybreak),
}

/// 从 operation 推导出的请求能力约束
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityRequirements {
    operation: OperationKind,
    features: BTreeSet<Feature>,
    requested_output_tokens: Option<u64>,
}

impl CapabilityRequirements {
    /// 创建仅要求 operation 的能力约束
    #[must_use]
    pub fn new(operation: OperationKind) -> Self {
        Self {
            operation,
            features: BTreeSet::new(),
            requested_output_tokens: None,
        }
    }

    /// 增加稳定能力要求
    #[must_use]
    pub fn require(mut self, feature: Feature) -> Self {
        self.features.insert(feature);
        self
    }

    /// 设置请求的最大输出 token 数
    #[must_use]
    pub const fn with_requested_output_tokens(mut self, tokens: Option<u64>) -> Self {
        self.requested_output_tokens = tokens;
        self
    }

    /// 返回 operation 分类
    #[must_use]
    pub const fn operation(&self) -> OperationKind {
        self.operation
    }

    /// 返回全部稳定能力要求
    #[must_use]
    pub fn features(&self) -> &BTreeSet<Feature> {
        &self.features
    }

    /// 返回请求的最大输出 token 数
    #[must_use]
    pub const fn requested_output_tokens(&self) -> Option<u64> {
        self.requested_output_tokens
    }
}

/// 同一客户端连接内由 Provider 生成并解释的不透明会话状态
///
/// Core 只在重试和路由过程中保持该值；协议层只能把 Provider 返回的状态原样带入
/// 下一轮，不能读取或改写正文
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderSessionState {
    provider: String,
    payload: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extension_owner: Option<Box<ExtensionSessionOwner>>,
}

/// 受管扩展会话的宿主归属，不能把插件私有状态交给原生 Provider 解码
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionSessionOwner {
    pub instance_id: String,
    pub contribution_id: String,
    pub adapter_id: String,
    pub generation: u64,
    pub incarnation: String,
    pub connection_local: bool,
}

impl ProviderSessionState {
    /// 创建 Provider 私有会话状态
    ///
    /// # Errors
    ///
    /// Provider 名称无效时返回错误
    pub fn new(
        provider: impl Into<String>,
        payload: Map<String, Value>,
    ) -> Result<Self, OperationError> {
        let provider = provider.into();
        validate_text(&provider, 64, true, None).map_err(|_| OperationError::EmptyField {
            field: "provider_session_state provider",
        })?;
        Ok(Self {
            provider,
            payload,
            extension_owner: None,
        })
    }

    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    #[must_use]
    pub const fn payload(&self) -> &Map<String, Value> {
        &self.payload
    }

    #[must_use]
    pub fn with_extension_owner(mut self, owner: ExtensionSessionOwner) -> Self {
        self.extension_owner = Some(Box::new(owner));
        self
    }

    #[must_use]
    pub fn extension_owner(&self) -> Option<&ExtensionSessionOwner> {
        self.extension_owner.as_deref()
    }
}

impl fmt::Debug for ProviderSessionState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderSessionState")
            .field("provider", &self.provider)
            .field("payload", &"<not included in Debug>")
            .finish()
    }
}

/// 客户端协议交给 Provider 的不透明 JSON object
///
/// Core 只负责在路由和重试过程中保持该值，不读取或改写正文
/// 协议 adapter
/// 与对应 Provider 共同拥有其语义
#[derive(Clone, PartialEq)]
pub struct ProtocolPayload {
    protocol: String,
    body: Map<String, Value>,
    raw_json_body: Option<Bytes>,
    context: Map<String, Value>,
}

impl ProtocolPayload {
    /// 创建协议不透明正文
    ///
    /// # Errors
    ///
    /// 协议名称为空、过长或含控制字符时返回错误
    pub fn json_object(
        protocol: impl Into<String>,
        body: Map<String, Value>,
    ) -> Result<Self, OperationError> {
        let protocol = protocol.into();
        validate_text(&protocol, 64, true, None).map_err(|_| OperationError::EmptyField {
            field: "protocol_payload protocol",
        })?;
        Ok(Self {
            protocol,
            body,
            raw_json_body: None,
            context: Map::new(),
        })
    }

    /// 只解析一次入站正文，保证路由使用的字段和透传字节来自同一份请求
    pub fn from_json_bytes(
        protocol: impl Into<String>,
        body: Bytes,
    ) -> Result<Self, OperationError> {
        let object = serde_json::from_slice(&body).map_err(|_| OperationError::EmptyField {
            field: "protocol_payload body",
        })?;
        let mut payload = Self::json_object(protocol, object)?;
        payload.raw_json_body = Some(body);
        Ok(payload)
    }

    #[must_use]
    pub fn raw_json_body(&self) -> Option<&Bytes> {
        self.raw_json_body.as_ref()
    }

    /// 返回协议名称
    #[must_use]
    pub fn protocol(&self) -> &str {
        &self.protocol
    }

    /// 返回仅供对应 Provider 解释的 JSON object
    #[must_use]
    pub const fn body(&self) -> &Map<String, Value> {
        &self.body
    }

    /// 附着不写入 wire body 的协议连接上下文
    ///
    /// Core 只保留该值；对应 Provider 可以读取已知键，未知键必须忽略
    #[must_use]
    pub fn with_context(mut self, context: Map<String, Value>) -> Self {
        self.context = context;
        self
    }

    /// 返回仅供对应 Provider 解释的非 wire 上下文
    #[must_use]
    pub const fn context(&self) -> &Map<String, Value> {
        &self.context
    }
}

impl fmt::Debug for ProtocolPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProtocolPayload")
            .field("protocol", &self.protocol)
            .field("body", &"<not included in Debug>")
            .field("context", &"<not included in Debug>")
            .finish()
    }
}

/// 协议 adapter 与 Provider 之间不透明传递的 JSON 正文
///
/// Core 保留字节与非 wire 上下文，不验证、解析或改写正文；
/// 请求载荷与原生模型目录均由协议 adapter 和对应 Provider 共同拥有语义
#[derive(Clone, PartialEq, Eq)]
pub struct RawJsonPayload {
    protocol: String,
    body: Bytes,
    context: Map<String, Value>,
    translated: bool,
}

impl RawJsonPayload {
    /// 创建不透明的协议 JSON 正文
    ///
    /// # Errors
    ///
    /// 协议名称为空、过长或含控制字符时返回错误
    pub fn new(protocol: impl Into<String>, body: Bytes) -> Result<Self, OperationError> {
        let protocol = protocol.into();
        validate_text(&protocol, 64, true, None).map_err(|_| OperationError::EmptyField {
            field: "raw_json_payload protocol",
        })?;
        Ok(Self {
            protocol,
            body,
            context: Map::new(),
            translated: false,
        })
    }

    /// 返回协议名称
    #[must_use]
    pub fn protocol(&self) -> &str {
        &self.protocol
    }

    /// 返回协议正文的 JSON 字节
    #[must_use]
    pub const fn body(&self) -> &Bytes {
        &self.body
    }

    /// 附着不写入 wire body 的协议连接上下文
    #[must_use]
    pub fn with_context(mut self, context: Map<String, Value>) -> Self {
        self.context = context;
        self
    }

    /// 返回仅供对应 Provider 解释的非 wire 上下文
    #[must_use]
    pub const fn context(&self) -> &Map<String, Value> {
        &self.context
    }
}

impl fmt::Debug for RawJsonPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RawJsonPayload")
            .field("protocol", &self.protocol)
            .field("body", &"<not included in Debug>")
            .field("context", &"<not included in Debug>")
            .finish()
    }
}

#[derive(Debug, Clone, Copy)]
pub enum HttpUploadError {
    Invalid(&'static str),
    TooLarge,
}

type UploadStream = BoxStream<'static, Result<Bytes, HttpUploadError>>;

/// 操作快照可以克隆，未读的客户端正文只能交给一次实际发送
#[derive(Clone)]
pub struct HttpUpload(Arc<Mutex<Option<UploadStream>>>);

impl HttpUpload {
    #[must_use]
    pub fn take(&self) -> Option<UploadStream> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

impl PartialEq for HttpUpload {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for HttpUpload {}

/// Provider HTTP 端点使用的不透明字节正文
///
/// 与 [`RawJsonPayload`] 不同，这里不要求正文是 JSON
/// Core 持有正文和非 wire 上下文，最终 origin、路径与账号认证仍由 Provider 决定
#[derive(Clone, PartialEq, Eq)]
pub struct RawHttpPayload {
    protocol: String,
    body: Bytes,
    upload: Option<HttpUpload>,
    context: Map<String, Value>,
    translated: bool,
}

impl RawHttpPayload {
    /// 创建不透明 HTTP 正文
    ///
    /// # Errors
    ///
    /// 协议名称为空、过长或含控制字符时返回错误
    pub fn new(protocol: impl Into<String>, body: Bytes) -> Result<Self, OperationError> {
        let protocol = protocol.into();
        validate_text(&protocol, 64, true, None).map_err(|_| OperationError::EmptyField {
            field: "raw_http_payload protocol",
        })?;
        Ok(Self {
            protocol,
            body,
            upload: None,
            context: Map::new(),
            translated: false,
        })
    }

    /// 流式上传时 body 只包含已校验的首块，后续内容不可重放
    #[must_use]
    pub fn with_upload(mut self, remaining: UploadStream) -> Self {
        self.upload = Some(HttpUpload(Arc::new(Mutex::new(Some(remaining)))));
        self
    }

    #[must_use]
    pub const fn upload(&self) -> Option<&HttpUpload> {
        self.upload.as_ref()
    }

    #[must_use]
    pub fn protocol(&self) -> &str {
        &self.protocol
    }

    /// 流式上传仅返回首块，发送方还需消费 upload 中的后续内容
    #[must_use]
    pub const fn body(&self) -> &Bytes {
        &self.body
    }

    #[must_use]
    pub fn with_context(mut self, context: Map<String, Value>) -> Self {
        self.context = context;
        self
    }

    #[must_use]
    pub const fn context(&self) -> &Map<String, Value> {
        &self.context
    }
}

impl fmt::Debug for RawHttpPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RawHttpPayload")
            .field("protocol", &self.protocol)
            .field("body", &"<not included in Debug>")
            .field("context", &"<not included in Debug>")
            .finish()
    }
}

/// 通用生成请求
#[derive(Clone)]
pub struct GenerateRequest {
    payload: Arc<GeneratePayload>,
    string_digests: Weak<StringDigests>,
}

// 传输时的计算结果不属于请求语义，也不延长中间件正文的生命周期
impl PartialEq for GenerateRequest {
    fn eq(&self, other: &Self) -> bool {
        self.payload == other.payload
    }
}

#[derive(Clone, PartialEq)]
struct GeneratePayload {
    source_protocol: Option<String>,
    requires_native_protocol: bool,
    source_image_generation: bool,
    wire_facts: RequestFacts,
    protocol_payload: ProtocolPayload,
    client_session_id: Option<String>,
    client_turn: Option<ClientTurn>,
    provider_session_state: Option<ProviderSessionState>,
    source_requirements: Option<CapabilityRequirements>,
    inherited_capability_requirements: Option<CapabilityRequirements>,
}

/// 协议入口确认的客户端推理轮次，不使用连接路由键猜测身份
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientTurn {
    thread_id: String,
    turn_id: String,
}

fn valid_client_identity(value: &str) -> bool {
    validate_text(value, 256, false, None).is_ok() && !value.trim().is_empty()
}

impl ClientTurn {
    pub fn new(thread_id: String, turn_id: String) -> Option<Self> {
        if !valid_client_identity(&thread_id) || !valid_client_identity(&turn_id) {
            return None;
        }
        Some(Self { thread_id, turn_id })
    }

    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }
}

impl GenerateRequest {
    /// 绑定当前入站正文的候选索引，使用方须按最终字节查找
    pub fn set_string_digests(&mut self, digests: &Arc<StringDigests>) {
        self.string_digests = Arc::downgrade(digests);
    }

    /// 请求准备结束后允许索引失效，不能据此判定是否续接
    #[must_use]
    pub fn string_digests(&self) -> Weak<StringDigests> {
        self.string_digests.clone()
    }

    /// 只在命中后对共享请求执行写时复制，重试持有的原请求仍可独立使用
    pub(crate) fn apply_prompt_edit(&mut self, edit: gateway_protocol::prompt_rewrite::PromptEdit) {
        let wire = match self.protocol_payload().raw_json_body() {
            Some(body) => {
                let Some(updated) = edit.wire(body) else {
                    return;
                };
                Some(Bytes::from(updated))
            }
            None => None,
        };
        let payload = Arc::make_mut(&mut self.payload);
        edit.apply(&mut payload.protocol_payload.body);
        payload.protocol_payload.raw_json_body = wire;
        // 只编辑字符串内容，能力、角色与工具结构仍使用已有的 wire_facts
    }

    /// 返回可信入口协议，直接转换只能更新当前 wire，不能改写请求来源
    #[must_use]
    pub fn source_protocol(&self) -> &str {
        self.payload
            .source_protocol
            .as_deref()
            .unwrap_or_else(|| self.payload.protocol_payload.protocol())
    }

    /// 创建携带协议不透明正文的生成请求
    ///
    /// 完整请求以原始 wire object 保存，协议层提取路由与权限所需的纯事实
    /// Provider 在选定账号后编排协议转换与私有字段处理
    #[must_use]
    pub fn from_protocol_payload(protocol_payload: ProtocolPayload) -> Self {
        Self {
            string_digests: Weak::new(),
            payload: Arc::new(GeneratePayload {
                source_protocol: None,
                requires_native_protocol: false,
                source_image_generation: false,
                wire_facts: request_facts(protocol_payload.protocol(), protocol_payload.body()),
                protocol_payload,
                client_session_id: None,
                client_turn: None,
                provider_session_state: None,
                source_requirements: None,
                inherited_capability_requirements: None,
            }),
        }
    }

    /// 原生入口只接受模型目录明确声明的生成协议
    #[must_use]
    pub fn requiring_native_protocol(mut self) -> Self {
        Arc::make_mut(&mut self.payload).requires_native_protocol = true;
        self
    }

    #[must_use]
    pub fn requires_native_protocol(&self) -> bool {
        self.payload.requires_native_protocol || self.daybreak().is_some()
    }

    #[must_use]
    pub fn daybreak(&self) -> Option<Daybreak> {
        self.payload.wire_facts.daybreak
    }

    #[must_use]
    pub fn with_client_session_id(mut self, id: Option<String>) -> Self {
        Arc::make_mut(&mut self.payload).client_session_id =
            id.filter(|value| valid_client_identity(value));
        self
    }

    #[must_use]
    pub fn client_session_id(&self) -> Option<&str> {
        self.payload.client_session_id.as_deref()
    }

    #[must_use]
    pub fn with_client_turn(mut self, client_turn: Option<ClientTurn>) -> Self {
        Arc::make_mut(&mut self.payload).client_turn = client_turn;
        self
    }

    pub fn client_turn(&self) -> Option<&ClientTurn> {
        self.payload.client_turn.as_ref()
    }

    /// 附着同一客户端连接上一轮由 Provider 返回的不透明状态
    #[must_use]
    pub fn with_provider_session_state(mut self, state: ProviderSessionState) -> Self {
        self.set_provider_session_state(state);
        self
    }

    /// 原地附着会话状态；payload 独占时不复制正文
    pub fn set_provider_session_state(&mut self, state: ProviderSessionState) {
        Arc::make_mut(&mut self.payload).provider_session_state = Some(state);
    }

    /// 返回最大输出 token 数
    #[must_use]
    pub fn max_output_tokens(&self) -> Option<u64> {
        self.payload.wire_facts.max_output_tokens
    }

    /// 返回客户端提供的 prompt cache 路由键
    #[must_use]
    pub fn prompt_cache_key(&self) -> Option<&str> {
        gateway_protocol::request::prompt_cache_key(self.protocol_payload().body())
            .filter(|key| !key.trim().is_empty())
    }

    /// 返回原始请求是否要求 Provider 原生 continuation
    #[must_use]
    pub fn native_continuation_requested(&self) -> bool {
        self.payload.wire_facts.native_continuation
    }

    /// 返回客户端是否请求了图片生成工具
    #[must_use]
    pub fn image_generation_requested(&self) -> bool {
        self.payload.source_image_generation || self.payload.wire_facts.image_generation
    }

    /// 返回指定 Provider 的连接内会话状态
    #[must_use]
    pub fn provider_session_state(&self, provider: &str) -> Option<&ProviderSessionState> {
        self.payload
            .provider_session_state
            .as_ref()
            .filter(|state| state.provider() == provider)
    }

    /// 返回协议不透明正文
    #[must_use]
    pub fn protocol_payload(&self) -> &ProtocolPayload {
        &self.payload.protocol_payload
    }

    fn requirements(&self) -> CapabilityRequirements {
        if let Some(requirements) = &self.payload.source_requirements {
            return requirements.clone();
        }
        let mut requirements = self.wire_capability_requirements();
        if let Some(inherited) = &self.payload.inherited_capability_requirements {
            for feature in inherited.features() {
                requirements = requirements.require(*feature);
            }
        }
        requirements
    }

    /// 返回当前 wire 的能力要求，不混入转换前或中间件继承的要求
    #[must_use]
    pub fn wire_capability_requirements(&self) -> CapabilityRequirements {
        let facts = self.payload.wire_facts;
        let mut requirements = CapabilityRequirements::new(OperationKind::Generate)
            .with_requested_output_tokens(facts.max_output_tokens);
        if let Some(tier) = facts.daybreak {
            requirements = requirements.require(Feature::Daybreak(tier));
        }
        for (requested, feature) in [
            (facts.tools, Feature::Tools),
            (facts.vision, Feature::Vision),
            (facts.reasoning, Feature::Reasoning),
            (facts.json_schema, Feature::JsonSchema),
            (facts.native_continuation, Feature::NativeContinuation),
        ] {
            if requested {
                requirements = requirements.require(feature);
            }
        }
        requirements
    }
}

impl fmt::Debug for GenerateRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GenerateRequest")
            .field(
                "provider_session_state",
                &self
                    .payload
                    .provider_session_state
                    .as_ref()
                    .map(|_| "<present>"),
            )
            .field("protocol_payload", self.protocol_payload())
            .finish()
    }
}

/// 图像 API 的稳定端点语义
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageRequestKind {
    /// 从文本生成图像
    Generation,
    /// 使用输入图像执行编辑
    Edit,
}

/// 图像生成或编辑请求
#[derive(Clone, PartialEq)]
pub struct ImageRequest {
    kind: ImageRequestKind,
    payload: RawJsonPayload,
}

impl ImageRequest {
    /// 创建携带原始协议 JSON 正文的图像请求
    #[must_use]
    pub const fn from_raw_json(kind: ImageRequestKind, payload: RawJsonPayload) -> Self {
        Self { kind, payload }
    }

    /// 返回图像 API 端点语义
    #[must_use]
    pub const fn kind(&self) -> ImageRequestKind {
        self.kind
    }

    /// 返回未经重编码的协议 JSON 正文
    #[must_use]
    pub const fn payload(&self) -> &RawJsonPayload {
        &self.payload
    }
}

impl fmt::Debug for ImageRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImageRequest")
            .field("kind", &self.kind)
            .field("payload", &"<not included in Debug>")
            .finish()
    }
}

/// Provider 原生 standalone search 请求
#[derive(Clone, PartialEq, Eq)]
pub struct StandaloneSearchRequest {
    payload: RawJsonPayload,
}

impl StandaloneSearchRequest {
    /// 创建携带原始协议 JSON 正文的 standalone search 请求
    #[must_use]
    pub const fn from_raw_json(payload: RawJsonPayload) -> Self {
        Self { payload }
    }

    /// 返回未经重编码的协议 JSON 正文
    #[must_use]
    pub const fn payload(&self) -> &RawJsonPayload {
        &self.payload
    }
}

impl fmt::Debug for StandaloneSearchRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StandaloneSearchRequest")
            .field("payload", &"<not included in Debug>")
            .finish()
    }
}

/// 使用目标模型的 Provider 原生 Token 计数请求
#[derive(Clone, PartialEq, Eq)]
pub struct TokenCountRequest {
    payload: RawJsonPayload,
    requires_native_protocol: bool,
}

impl TokenCountRequest {
    #[must_use]
    pub const fn from_raw_json(payload: RawJsonPayload) -> Self {
        Self {
            payload,
            requires_native_protocol: false,
        }
    }

    /// 原生计数入口只接受目录明确声明的同协议模型
    #[must_use]
    pub const fn requiring_native_protocol(mut self) -> Self {
        self.requires_native_protocol = true;
        self
    }

    #[must_use]
    pub const fn requires_native_protocol(&self) -> bool {
        self.requires_native_protocol
    }

    #[must_use]
    pub const fn payload(&self) -> &RawJsonPayload {
        &self.payload
    }
}

impl fmt::Debug for TokenCountRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenCountRequest")
            .field("payload", &"<not included in Debug>")
            .finish()
    }
}

/// 端点声明的账号使用方式
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointAccount {
    #[default]
    None,
    Schedule,
    Bound {
        parameter: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderEndpoint {
    pub method: String,
    pub path: String,
    pub operation: String,
    pub model: Option<String>,
    pub account: EndpointAccount,
    pub websocket: bool,
}

/// 路径参数和实际路径仅供执行，调试输出只包含注册模板
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointMatch {
    pub provider: ProviderKind,
    pub endpoint: ProviderEndpoint,
    pub path: String,
    pub parameters: BTreeMap<String, String>,
    pub upstream_model: Option<UpstreamModelId>,
    pub requested_model: Option<PublicModelId>,
    pub(crate) generation: ExtensionSetId,
}

impl fmt::Debug for EndpointMatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointMatch")
            .field("provider", &self.provider)
            .field("endpoint", &self.endpoint)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// API 可公开的 Provider HTTP method 集合；不自动包含 `HEAD` 或任意 method
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderHttpMethod {
    Get,
    Post,
    /// 实际动词由本次注册端点持有
    Custom,
}

impl ProviderHttpMethod {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Custom => "CUSTOM",
        }
    }
}

/// 已由 API 解析的单个 HTTP header；值不会出现在 `Debug`
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderHttpHeader {
    name: String,
    value: Bytes,
}

impl ProviderHttpHeader {
    #[must_use]
    pub fn new(name: impl Into<String>, value: Bytes) -> Self {
        Self {
            name: name.into(),
            value,
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn value(&self) -> &Bytes {
        &self.value
    }
}

impl fmt::Debug for ProviderHttpHeader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderHttpHeader")
            .field("name", &self.name)
            .field("value", &"<not included in Debug>")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
enum HttpEndpoint {
    Native(String),
    Registered(Arc<EndpointMatch>),
}

/// Provider 显式声明的 HTTP 操作
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderHttpRequest {
    endpoint: HttpEndpoint,
    method: ProviderHttpMethod,
    query: Option<String>,
    headers: Vec<ProviderHttpHeader>,
    payload: RawHttpPayload,
}

impl ProviderHttpRequest {
    /// # Errors
    ///
    /// endpoint 不是安全符号名，query 或 headers 超过边界时返回错误
    pub fn new(
        endpoint: impl Into<String>,
        method: ProviderHttpMethod,
        query: Option<String>,
        headers: Vec<ProviderHttpHeader>,
        payload: RawHttpPayload,
    ) -> Result<Self, OperationError> {
        let endpoint = endpoint.into();
        let valid_endpoint = !endpoint.is_empty()
            && endpoint.len() <= 64
            && endpoint != "."
            && endpoint != ".."
            && endpoint
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
        if !valid_endpoint || method == ProviderHttpMethod::Custom {
            return Err(OperationError::EmptyField {
                field: "provider_http_request",
            });
        }
        Self::build(
            HttpEndpoint::Native(endpoint),
            method,
            query,
            headers,
            payload,
        )
    }

    pub fn for_endpoint(
        matched: EndpointMatch,
        query: Option<String>,
        headers: Vec<ProviderHttpHeader>,
        payload: RawHttpPayload,
    ) -> Result<Self, OperationError> {
        if payload.protocol() != "provider-http" {
            return Err(OperationError::EmptyField {
                field: "provider_http_request",
            });
        }
        let method = match matched.endpoint.method.as_str() {
            "GET" => ProviderHttpMethod::Get,
            "POST" => ProviderHttpMethod::Post,
            _ => ProviderHttpMethod::Custom,
        };
        Self::build(
            HttpEndpoint::Registered(Arc::new(matched)),
            method,
            query,
            headers,
            payload,
        )
    }

    fn build(
        endpoint: HttpEndpoint,
        method: ProviderHttpMethod,
        query: Option<String>,
        headers: Vec<ProviderHttpHeader>,
        payload: RawHttpPayload,
    ) -> Result<Self, OperationError> {
        let valid_query = query.as_ref().is_none_or(|query| {
            query.len() <= 8 * 1024 && !query.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | 0))
        });
        let valid_headers = headers.len() <= 64
            && headers
                .iter()
                .try_fold(0_usize, |total, header| {
                    let valid_name = header.name.len() <= 128
                        && http::HeaderName::from_bytes(header.name.as_bytes()).is_ok();
                    let valid_value = header.value.len() <= 8 * 1024
                        && !header
                            .value
                            .iter()
                            .any(|byte| matches!(byte, b'\r' | b'\n' | 0));
                    valid_name
                        .then_some(())
                        .filter(|_| valid_value)
                        .and_then(|()| total.checked_add(header.name.len() + header.value.len()))
                        .filter(|total| *total <= 32 * 1024)
                })
                .is_some();
        if !valid_query || !valid_headers {
            return Err(OperationError::EmptyField {
                field: "provider_http_request",
            });
        }
        Ok(Self {
            endpoint,
            method,
            query,
            headers,
            payload,
        })
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        match &self.endpoint {
            HttpEndpoint::Native(endpoint) => endpoint,
            HttpEndpoint::Registered(matched) => &matched.endpoint.operation,
        }
    }

    #[must_use]
    pub fn matched_endpoint(&self) -> Option<&EndpointMatch> {
        match &self.endpoint {
            HttpEndpoint::Native(_) => None,
            HttpEndpoint::Registered(matched) => Some(matched),
        }
    }

    #[must_use]
    pub const fn method(&self) -> ProviderHttpMethod {
        self.method
    }

    #[must_use]
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }

    #[must_use]
    pub fn headers(&self) -> &[ProviderHttpHeader] {
        &self.headers
    }

    #[must_use]
    pub const fn payload(&self) -> &RawHttpPayload {
        &self.payload
    }
}

impl fmt::Debug for ProviderHttpRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderHttpRequest")
            .field("endpoint", &self.endpoint())
            .field("method", &self.method)
            .field("query", &self.query.as_ref().map(|_| "<present>"))
            .field("header_count", &self.headers.len())
            .field("payload", &self.payload)
            .finish()
    }
}

/// 网关内部业务请求；不包含任何客户端 wire 或 Provider SDK 类型
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub enum Operation {
    /// 生成
    Generate(GenerateRequest),
    /// 图像生成
    GenerateImage(ImageRequest),
    /// Provider 原生 standalone search
    Search(StandaloneSearchRequest),
    /// 使用目标模型进行真实 Token 计数
    CountTokens(TokenCountRequest),
    /// Provider 显式登记的账号认证 HTTP 操作
    ProviderHttp(ProviderHttpRequest),
}

impl Operation {
    pub(crate) fn requires_native_protocol(&self) -> bool {
        match self {
            Self::Generate(request) => request.requires_native_protocol(),
            Self::CountTokens(request) => request.requires_native_protocol(),
            _ => false,
        }
    }

    /// 请求强制执行托管搜索时，按账号目录选择搜索目标
    #[must_use]
    pub fn requires_web_search(&self) -> bool {
        matches!(self, Self::Generate(request) if request.payload.wire_facts.requires_web_search)
    }

    /// 原生单次搜索可通过账号的搜索目标解析未选档的模型组
    #[must_use]
    pub fn is_native_web_search(&self) -> bool {
        matches!(self, Self::Generate(request) if {
            let payload = request.protocol_payload();
            payload.protocol() == gateway_protocol::genai::GENAI_PROTOCOL
                && gateway_protocol::genai::is_standalone_web_search(payload.body(), payload.context())
        })
    }

    /// 仅提取本次正文明确声明的推理档位，路由不继承 Provider 会话默认值
    pub(crate) fn requested_reasoning_effort(&self) -> Option<String> {
        let observation = match self {
            Self::Generate(request) => {
                let payload = request.protocol_payload();
                gateway_protocol::request::request_observation(
                    payload.protocol(),
                    payload.body(),
                    payload.context(),
                    None,
                )
            }
            Self::CountTokens(request) => {
                let payload = request.payload();
                let body = serde_json::from_slice::<Map<String, Value>>(payload.body()).ok()?;
                gateway_protocol::request::token_count_observation(
                    payload.protocol(),
                    &body,
                    payload.context(),
                )
            }
            _ => return None,
        };
        observation.reasoning_effort
    }

    pub(crate) fn with_inherited_capability_requirements(
        self,
        inherited: CapabilityRequirements,
    ) -> Result<Self, OperationError> {
        let Self::Generate(mut request) = self else {
            return Err(OperationError::EmptyField {
                field: "middleware capabilities",
            });
        };
        Arc::make_mut(&mut request.payload).inherited_capability_requirements = Some(inherited);
        Ok(Self::Generate(request))
    }

    /// 把协议正文编码为中间件可见的原始字节；不包含非 wire context 或会话状态
    ///
    /// # Errors
    ///
    /// 生成请求的 JSON object 无法编码时返回错误
    pub fn middleware_body(&self) -> Result<Bytes, OperationError> {
        match self {
            Self::Generate(request)
                if let Some(body) = request.protocol_payload().raw_json_body() =>
            {
                Ok(body.clone())
            }
            Self::Generate(request) => serde_json::to_vec(request.protocol_payload().body())
                .map(Bytes::from)
                .map_err(|_| OperationError::EmptyField {
                    field: "protocol_payload body",
                }),
            Self::GenerateImage(request) => Ok(request.payload().body().clone()),
            Self::Search(request) => Ok(request.payload().body().clone()),
            Self::CountTokens(request) => Ok(request.payload().body().clone()),
            Self::ProviderHttp(request) if request.payload().upload().is_some() => {
                Err(OperationError::StreamingBody)
            }
            Self::ProviderHttp(request) => Ok(request.payload().body().clone()),
        }
    }

    /// 写回中间件返回的协议与正文，同时保留宿主持有的非 wire context
    ///
    /// 同协议是正文替换；跨协议只能使用既有 direct-once 转换边界，不能借中间件
    /// 绕过重复转换保护
    ///
    /// # Errors
    ///
    /// 协议名或正文无效，或请求已经发生过一次跨协议转换时返回错误
    pub fn replace_middleware_wire(
        self,
        protocol: impl Into<String>,
        body: Bytes,
    ) -> Result<Self, OperationError> {
        let protocol = protocol.into();
        if self.protocol() != protocol {
            return self.translate_protocol_wire(protocol, body);
        }
        let context = match &self {
            Self::Generate(request) => request.protocol_payload().context().clone(),
            Self::GenerateImage(request) => request.payload().context().clone(),
            Self::Search(request) => request.payload().context().clone(),
            Self::CountTokens(request) => request.payload().context().clone(),
            Self::ProviderHttp(request) => request.payload().context().clone(),
        };
        self.replace_protocol_wire(Some(body), context)
    }

    /// 替换协议正文和非 wire 上下文，同时保留 operation 类别、Provider 会话状态与
    /// 原协议名称
    /// `body=None` 表示只改上下文，避免无加工路径重新编码正文
    ///
    /// # Errors
    ///
    /// Generate 的替换正文不是 JSON object 时返回错误；原始 JSON 端点继续按字节保存
    pub fn replace_protocol_wire(
        self,
        body: Option<Bytes>,
        context: Map<String, Value>,
    ) -> Result<Self, OperationError> {
        self.replace_protocol_wire_inner(None, body, context)
    }

    /// 把一次已选择的协议转换结果写回 operation，同时保留非 wire 上下文和
    /// Provider 会话状态
    /// 该方法只验证公共载荷形状，不解释目标协议字段
    ///
    /// # Errors
    ///
    /// 目标协议名无效，或 Generate 的目标正文不是 JSON object 时返回错误
    pub fn translate_protocol_wire(
        self,
        target_protocol: impl Into<String>,
        body: Bytes,
    ) -> Result<Self, OperationError> {
        let target_protocol = target_protocol.into();
        validate_text(&target_protocol, 64, true, None).map_err(|_| {
            OperationError::EmptyField {
                field: "translated protocol",
            }
        })?;
        if self.protocol() == target_protocol || self.protocol_was_translated() {
            return Err(OperationError::EmptyField {
                field: "direct protocol translation",
            });
        }
        let context = match &self {
            Self::Generate(request) => request.protocol_payload().context().clone(),
            Self::GenerateImage(request) => request.payload().context().clone(),
            Self::Search(request) => request.payload().context().clone(),
            Self::CountTokens(request) => request.payload().context().clone(),
            Self::ProviderHttp(request) => request.payload().context().clone(),
        };
        self.replace_protocol_wire_inner(Some(target_protocol), Some(body), context)
    }

    fn protocol_was_translated(&self) -> bool {
        match self {
            Self::Generate(request) => request.payload.source_requirements.is_some(),
            Self::GenerateImage(request) => request.payload().translated,
            Self::Search(request) => request.payload().translated,
            Self::CountTokens(request) => request.payload().translated,
            Self::ProviderHttp(request) => request.payload().translated,
        }
    }

    fn replace_protocol_wire_inner(
        self,
        target_protocol: Option<String>,
        body: Option<Bytes>,
        context: Map<String, Value>,
    ) -> Result<Self, OperationError> {
        let translating = target_protocol.is_some();
        match self {
            Self::Generate(request) => {
                let source_requirements = translating.then(|| request.requirements());
                let source_image_generation = translating && request.image_generation_requested();
                // 修改上下文不改变正文事实；只有新 wire 才需要重新扫描输入
                let mut payload = Arc::unwrap_or_clone(request.payload);
                if let Some(body) = body {
                    let object =
                        serde_json::from_slice::<Map<String, Value>>(&body).map_err(|_| {
                            OperationError::EmptyField {
                                field: "protocol_payload body",
                            }
                        })?;
                    if let Some(protocol) = target_protocol {
                        payload.source_protocol = Some(payload.protocol_payload.protocol.clone());
                        payload.protocol_payload.protocol = protocol;
                    }
                    payload.wire_facts =
                        request_facts(payload.protocol_payload.protocol(), &object);
                    if payload.protocol_payload.raw_json_body.is_some() {
                        payload.protocol_payload.raw_json_body = Some(body);
                    }
                    payload.protocol_payload.body = object;
                }
                payload.protocol_payload.context = context;
                // 跨协议转换不能抹去已识别的生图权限要求，也不解释目标私有协议
                payload.source_image_generation |= source_image_generation;
                if let Some(requirements) = source_requirements {
                    payload.source_requirements = Some(requirements);
                }
                Ok(Self::Generate(GenerateRequest {
                    payload: Arc::new(payload),
                    string_digests: request.string_digests,
                }))
            }
            Self::GenerateImage(request) => {
                let payload = request.payload;
                Ok(Self::GenerateImage(ImageRequest {
                    kind: request.kind,
                    payload: RawJsonPayload {
                        protocol: target_protocol.unwrap_or(payload.protocol),
                        body: body.unwrap_or(payload.body),
                        context,
                        translated: payload.translated || translating,
                    },
                }))
            }
            Self::Search(request) => {
                let payload = request.payload;
                Ok(Self::Search(StandaloneSearchRequest {
                    payload: RawJsonPayload {
                        protocol: target_protocol.unwrap_or(payload.protocol),
                        body: body.unwrap_or(payload.body),
                        context,
                        translated: payload.translated || translating,
                    },
                }))
            }
            Self::CountTokens(request) => {
                let payload = request.payload;
                Ok(Self::CountTokens(TokenCountRequest {
                    requires_native_protocol: request.requires_native_protocol,
                    payload: RawJsonPayload {
                        protocol: target_protocol.unwrap_or(payload.protocol),
                        body: body.unwrap_or(payload.body),
                        context,
                        translated: payload.translated || translating,
                    },
                }))
            }
            Self::ProviderHttp(request) => {
                let payload = request.payload;
                if payload.upload.is_some() && body.is_some() {
                    return Err(OperationError::StreamingBody);
                }
                Ok(Self::ProviderHttp(ProviderHttpRequest {
                    endpoint: request.endpoint,
                    method: request.method,
                    query: request.query,
                    headers: request.headers,
                    payload: RawHttpPayload {
                        protocol: target_protocol.unwrap_or(payload.protocol),
                        body: body.unwrap_or(payload.body),
                        upload: payload.upload,
                        context,
                        translated: payload.translated || translating,
                    },
                }))
            }
        }
    }

    /// 返回协议 adapter 持有的不透明格式标识
    #[must_use]
    pub fn protocol(&self) -> &str {
        match self {
            Self::Generate(request) => request.protocol_payload().protocol(),
            Self::GenerateImage(request) => request.payload().protocol(),
            Self::Search(request) => request.payload().protocol(),
            Self::CountTokens(request) => request.payload().protocol(),
            Self::ProviderHttp(request) => request.payload().protocol(),
        }
    }

    /// 附着协议连接持有的 Provider 私有状态；非生成 operation 保持不变
    #[must_use]
    pub fn with_provider_session_state(self, state: ProviderSessionState) -> Self {
        match self {
            Self::Generate(request) => Self::Generate(request.with_provider_session_state(state)),
            operation => operation,
        }
    }

    /// 原地附着 Provider 私有状态；payload 独占时不复制正文
    pub fn set_provider_session_state(&mut self, state: ProviderSessionState) {
        if let Self::Generate(request) = self {
            request.set_provider_session_state(state);
        }
    }

    /// 返回稳定 operation 分类
    #[must_use]
    pub const fn kind(&self) -> OperationKind {
        match self {
            Self::Generate(_) => OperationKind::Generate,
            Self::GenerateImage(_) => OperationKind::GenerateImage,
            Self::Search(_) => OperationKind::Search,
            Self::CountTokens(_) => OperationKind::CountTokens,
            Self::ProviderHttp(_) => OperationKind::ProviderHttp,
        }
    }

    /// 推导 Router 使用的能力要求
    #[must_use]
    pub fn capability_requirements(&self) -> CapabilityRequirements {
        match self {
            Self::Generate(request) => request.requirements(),
            Self::GenerateImage(_) => CapabilityRequirements::new(OperationKind::GenerateImage),
            Self::Search(_) => CapabilityRequirements::new(OperationKind::Search),
            Self::CountTokens(_) => CapabilityRequirements::new(OperationKind::CountTokens),
            Self::ProviderHttp(_) => CapabilityRequirements::new(OperationKind::ProviderHttp),
        }
    }

    /// 返回该 operation 是否代表一次图片生成请求
    #[must_use]
    pub fn image_generation_requested(&self) -> bool {
        match self {
            Self::Generate(request) => request.image_generation_requested(),
            Self::GenerateImage(_) => true,
            Self::Search(_) | Self::CountTokens(_) | Self::ProviderHttp(_) => false,
        }
    }

    /// 返回当前 Provider 的连接内私有状态
    #[must_use]
    pub fn provider_session_state(&self, provider: &str) -> Option<&ProviderSessionState> {
        match self {
            Self::Generate(request) => request.provider_session_state(provider),
            Self::GenerateImage(_)
            | Self::Search(_)
            | Self::CountTokens(_)
            | Self::ProviderHttp(_) => None,
        }
    }
}

impl fmt::Debug for Operation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Operation")
            .field("kind", &self.kind())
            .field("payload", &"<not included in Debug>")
            .finish()
    }
}
