//! Codex Apps MCP 的控制消息和透明转发边界

use rmcp::model::{
    CallToolRequestMethod, ClientCapabilities, ConstString, ElicitResult, ElicitationAction,
    ElicitationCapability, ElicitationCreateRequestMethod, Implementation, InitializeRequest,
    InitializeRequestParams, InitializeResult, InitializeResultMethod, InitializedNotification,
    InitializedNotificationMethod, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    JsonRpcVersion2_0, ListToolsRequest, ListToolsRequestMethod, ListToolsResult,
    PaginatedRequestParams, PingRequestMethod, ProtocolVersion, RequestId, ServerCapabilities,
    ServerResult, Tool,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

// Codex Apps 默认走 initialize，不能跟随 SDK 的 LATEST 切到无握手协议
const PREFERRED_VERSION: ProtocolVersion = ProtocolVersion::V_2025_06_18;
pub const CLIENT_NAME: &str = "codex-mcp-client";
pub const INITIALIZE_ID: i64 = 0;

pub fn initialize(version: &str) -> impl Serialize {
    let mut capabilities = ClientCapabilities::default();
    capabilities.elicitation = Some(
        ElicitationCapability::new()
            .with_form(Default::default())
            .with_url(Default::default()),
    );
    let params = InitializeRequestParams::new(
        capabilities,
        Implementation::new(CLIENT_NAME, version).with_title("Codex"),
    )
    .with_protocol_version(PREFERRED_VERSION);
    JsonRpcRequest::new(
        RequestId::Number(INITIALIZE_ID),
        InitializeRequest::new(params),
    )
}

pub fn negotiated_version(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Version {
        protocol_version: ProtocolVersion,
    }

    let reply: JsonRpcResponse<Version> = serde_json::from_slice(body).ok()?;
    // 无握手协议还要求每次调用携带客户端元数据，不能仅切换 HTTP 版本头
    rmcp::select_protocol_version(
        ProtocolVersion::KNOWN_VERSIONS,
        &[reply.result.protocol_version],
    )
    .filter(ProtocolVersion::has_initialize)
    .map(|version| version.to_string())
}

pub fn initialized() -> impl Serialize {
    JsonRpcNotification {
        jsonrpc: JsonRpcVersion2_0,
        notification: InitializedNotification::default(),
    }
}

// rmcp 的 RequestId 数字仅支持 i64，网关还须保留客户端传入的 u64
fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_i64() || id.is_u64()
}

pub enum Discovery {
    Initialize(Value),
    ListTools(Value),
}

pub enum ClientRequest<'a> {
    Discover(Discovery),
    Call { id: Value, params: &'a str },
}

/// 只解析决定调用权限的字段，工具参数保留原文和原 ID
pub fn client_request(body: &[u8]) -> Option<ClientRequest<'_>> {
    #[derive(Deserialize)]
    struct Request<'a> {
        #[serde(rename = "jsonrpc")]
        _jsonrpc: JsonRpcVersion2_0,
        method: String,
        id: Value,
        #[serde(borrow)]
        params: Option<&'a RawValue>,
    }
    let request: Request<'_> = serde_json::from_slice(body).ok()?;
    let id = request.id;
    if !valid_id(&id) {
        return None;
    }
    match request.method.as_str() {
        InitializeResultMethod::VALUE => Some(ClientRequest::Discover(Discovery::Initialize(id))),
        ListToolsRequestMethod::VALUE => Some(ClientRequest::Discover(Discovery::ListTools(id))),
        CallToolRequestMethod::VALUE => Some(ClientRequest::Call {
            id,
            params: request.params?.get(),
        }),
        _ => None,
    }
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "jsonrpc")]
    _jsonrpc: JsonRpcVersion2_0,
    method: Option<String>,
    id: Option<Value>,
}

fn reply(id: &Value, result: impl Serialize) -> Value {
    json!({"jsonrpc": JsonRpcVersion2_0, "id": id, "result": result})
}

/// 下游通知和网关存活检查不需要上游账号
pub enum ControlResponse {
    Accepted,
    Reply(Value),
}

pub fn control_response(body: &[u8]) -> Option<ControlResponse> {
    let message: Envelope = serde_json::from_slice(body).ok()?;
    let method = message.method.as_deref()?;
    if method == InitializedNotificationMethod::VALUE && message.id.is_none() {
        return Some(ControlResponse::Accepted);
    }
    let id = message.id.filter(valid_id)?;
    (method == PingRequestMethod::VALUE)
        .then(|| ControlResponse::Reply(reply(&id, ServerResult::empty(()))))
}

/// 上游身份和版本来自本次握手，能力只声明当前无状态 MCP 入口实际提供的部分
pub fn initialize_reply(id: &Value, body: &[u8]) -> serde_json::Result<Value> {
    let response: JsonRpcResponse<InitializeResult> = serde_json::from_slice(body)?;
    let upstream = response.result;
    let mut capabilities = ServerCapabilities::default();
    capabilities.tools = upstream.capabilities.tools.map(|mut tools| {
        tools.list_changed = Some(false);
        tools
    });
    let result = InitializeResult::new(capabilities)
        .with_server_info(upstream.server_info)
        .with_protocol_version(upstream.protocol_version);
    Ok(reply(id, result))
}

pub fn list_tools(id: i64, cursor: Option<String>) -> impl Serialize {
    let request = match cursor {
        Some(cursor) => ListToolsRequest::with_param(
            PaginatedRequestParams::default().with_cursor(Some(cursor)),
        ),
        None => ListToolsRequest::default(),
    };
    JsonRpcRequest::new(RequestId::Number(id), request)
}

/// 只把工具名、上游连接器标记和输入结构交给 Provider 的发现策略
pub struct ToolDefinition<'a> {
    pub name: &'a str,
    pub connector: Option<&'a Value>,
    pub schema: &'a mut serde_json::Map<String, Value>,
}

pub type ToolFilter = dyn Fn(ToolDefinition<'_>) -> bool + Send + Sync;

/// 跨页收集开放的工具，保留工具定义，分页游标仅在当前上游会话内使用
#[derive(Default)]
pub struct ToolPages {
    tools: Vec<Tool>,
}

impl ToolPages {
    pub fn read_page(
        &mut self,
        body: &[u8],
        filter: impl Fn(ToolDefinition<'_>) -> bool,
    ) -> serde_json::Result<Option<String>> {
        let response: JsonRpcResponse<ListToolsResult> = serde_json::from_slice(body)?;
        for mut tool in response.result.tools {
            if self.tools.iter().any(|known| known.name == tool.name)
                || !filter(ToolDefinition {
                    name: &tool.name,
                    connector: tool.meta.as_ref().and_then(|meta| meta.get("connector_id")),
                    schema: std::sync::Arc::make_mut(&mut tool.input_schema),
                })
            {
                continue;
            }
            self.tools.push(tool);
        }
        Ok(response
            .result
            .next_cursor
            .filter(|cursor| !cursor.is_empty()))
    }

    pub fn into_reply(self, id: &Value) -> Value {
        let mut result = ServerResult::ListToolsResult(ListToolsResult::with_all_items(self.tools));
        result.strip_result_type_for_legacy_peer();
        reply(id, result)
    }
}

/// 只读取工具结果中与准入相关的字段，不复制音频、图片或签名地址
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutput<'a> {
    #[serde(default)]
    is_error: bool,
    #[serde(borrow)]
    structured_content: Option<&'a RawValue>,
    #[serde(default)]
    content: Vec<Block>,
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
}

pub fn tool_output(body: &[u8]) -> Option<ToolOutput<'_>> {
    #[derive(Deserialize)]
    struct Response<'a> {
        #[serde(borrow)]
        result: ToolOutput<'a>,
        error: Option<serde::de::IgnoredAny>,
    }
    let response = serde_json::from_slice::<Response<'_>>(body).ok()?;
    (response.error.is_none() && !response.result.is_error).then_some(response.result)
}

impl ToolOutput<'_> {
    fn texts(&self) -> impl Iterator<Item = &str> {
        self.content
            .iter()
            .filter(|block| block.kind == "text")
            .filter_map(|block| block.text.as_deref())
    }

    pub fn document<T: serde::de::DeserializeOwned>(&self) -> Option<T> {
        self.structured_content
            .and_then(|raw| serde_json::from_str(raw.get()).ok())
            .or_else(|| {
                self.texts()
                    .find_map(|text| serde_json::from_str(text).ok())
            })
    }

    /// 资源链接可同时附带使用说明和任务标签
    pub fn linked_texts(&self) -> Option<impl Iterator<Item = &str>> {
        self.content
            .iter()
            .any(|block| block.kind == "resource_link")
            .then(|| self.texts())
    }
}

/// 只判定消息方向和关联 ID，不反序列化媒体内容或重建工具结果
pub enum ServerMessage {
    Reply,
    Elicitation(Value),
}

pub fn server_message(body: &[u8], expected: &Value) -> Option<ServerMessage> {
    let message: Envelope = serde_json::from_slice(body).ok()?;
    let id = message.id?;
    match message.method.as_deref() {
        None if id == *expected => Some(ServerMessage::Reply),
        Some(ElicitationCreateRequestMethod::VALUE) if valid_id(&id) => {
            Some(ServerMessage::Elicitation(id))
        }
        _ => None,
    }
}

pub fn cancel_elicitation(id: Value) -> Value {
    reply(&id, ElicitResult::new(ElicitationAction::Cancel))
}
