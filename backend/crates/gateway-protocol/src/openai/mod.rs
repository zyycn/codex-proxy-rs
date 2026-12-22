//! 共享的 OpenAI 线协议类型、解析与编码入口

/// OpenAI 线协议载荷与事件的协议标识
pub const OPENAI_PROTOCOL: &str = "openai";

/// 视频 MCP 工具名由本地工具发现与上游调用校验共用
pub const VIDEO_METADATA_TOOL: &str = "video_understanding.get_metadata";
/// 已确认文件的音轨与画面读取工具
pub const VIDEO_VIEW_TOOL: &str = "video_understanding.video_view";

/// 只读取原生图像生成的流式开关，其他字段和校验仍交给上游
#[must_use]
pub fn image_generation_stream(body: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Options {
        stream: bool,
    }
    serde_json::from_slice::<Options>(body).is_ok_and(|options| options.stream)
}

/// 原生 Responses 客户端入口
pub const RESPONSES_PATH: &str = "/v1/responses";

/// Codex Responses Lite 的 HTTP 请求头
pub const X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER: &str =
    "x-openai-internal-codex-responses-lite";
/// Codex Responses Lite 在 WebSocket `client_metadata` 中的投影键
pub const WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY: &str =
    "ws_request_header_x_openai_internal_codex_responses_lite";
/// Codex memory consolidation 请求标记
pub const X_OPENAI_MEMGEN_REQUEST_HEADER: &str = "x-openai-memgen-request";

/// OpenAI Responses 请求中携带的 Codex 专属语义
pub mod codex;
/// OpenAI/Codex 事件语义、用量与限流字段编解码
pub mod events;
mod guardian;
mod headers;
pub mod mcp;
/// Server-Sent Events 帧的解析与编码
pub mod sse;
pub mod web_search;

pub use codex::{
    CodexResponsesRequestSemantics, WEBSOCKET_FRAME_CONTEXT_KEY, codex_account_session_id,
    codex_account_thread_id, codex_responses_request_semantics,
    codex_responses_request_semantics_with_turn_metadata, codex_session_id, codex_thread_id,
    codex_turn_id, context_turn_metadata, observed_turn_metadata, turn_metadata_session_id,
    turn_metadata_thread_id, turn_metadata_turn_id,
};
pub use guardian::{
    CODEX_AUTO_REVIEW_MODEL, CodexGuardianRole, capture_codex_guardian_identity,
    codex_guardian_role,
};

pub use headers::is_private_response_header;
pub(crate) use headers::{INSTALLATION_ID_HEADER, is_private_request_header};
