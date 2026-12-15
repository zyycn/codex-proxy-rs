//! OpenAI WebSocket 连接池的平台设置与边界校验

pub const DEFAULT_CHAT_COMPLETIONS_INCREMENTAL_MIN_BYTES: u64 = 1_048_576;
pub const MAX_CHAT_COMPLETIONS_INCREMENTAL_MIN_BYTES: u64 = 536_870_912;

const fn default_chat_completions_incremental_min_bytes() -> u64 {
    DEFAULT_CHAT_COMPLETIONS_INCREMENTAL_MIN_BYTES
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenAiWebSocketPoolSettings {
    pub max_age_ms: u64,
    pub max_connecting: u32,
    pub fast_path_budget_ms: u64,
    pub idle_timeout_ms: u64,
    pub stream_idle_timeout_ms: u64,
    #[serde(default)]
    pub chat_completions_incremental_enabled: bool,
    #[serde(default = "default_chat_completions_incremental_min_bytes")]
    pub chat_completions_incremental_min_bytes: u64,
}

impl Default for OpenAiWebSocketPoolSettings {
    fn default() -> Self {
        Self {
            max_age_ms: 3_300_000,
            max_connecting: 8,
            fast_path_budget_ms: 800,
            idle_timeout_ms: 300_000,
            stream_idle_timeout_ms: 300_000,
            chat_completions_incremental_enabled: false,
            chat_completions_incremental_min_bytes: DEFAULT_CHAT_COMPLETIONS_INCREMENTAL_MIN_BYTES,
        }
    }
}

impl OpenAiWebSocketPoolSettings {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.max_age_ms == 0 {
            return Err("openai_websocket_pool.max_age_ms");
        }
        if self.max_connecting == 0 {
            return Err("openai_websocket_pool.max_connecting");
        }
        if !(1..=15_000).contains(&self.fast_path_budget_ms) {
            return Err("openai_websocket_pool.fast_path_budget_ms");
        }
        if self.idle_timeout_ms == 0 {
            return Err("openai_websocket_pool.idle_timeout_ms");
        }
        if !(1..=MAX_CHAT_COMPLETIONS_INCREMENTAL_MIN_BYTES)
            .contains(&self.chat_completions_incremental_min_bytes)
        {
            return Err("openai_websocket_pool.chat_completions_incremental_min_bytes");
        }
        Ok(())
    }
}
