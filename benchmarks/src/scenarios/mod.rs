//! 请求场景标识、共享目标和各协议共用的 Responses 校验状态

mod http;
mod provider;
mod sse;
mod stability;
mod websocket;

use std::time::Instant;

use clap::ValueEnum;
use reqwest::{
    Client, Response,
    header::{CONTENT_TYPE, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    metrics::Timing,
    upstream::{self, Args},
};

pub(crate) use websocket::Socket;

type Check<T> = Result<T, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Scenario {
    Http,
    Retry,
    MiddlewareTimeout,
    Sse,
    Ws,
    Mixed,
    PluginHttp,
    PluginSse,
    PluginWs,
    PluginGenerate,
    PluginJob,
    #[value(skip)]
    #[serde(skip_deserializing)]
    Admin,
}

impl Scenario {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Retry => "retry",
            Self::MiddlewareTimeout => "middleware-timeout",
            Self::Sse => "sse",
            Self::Ws => "ws",
            Self::Mixed => "mixed",
            Self::PluginHttp => "plugin-http",
            Self::PluginSse => "plugin-sse",
            Self::PluginWs => "plugin-ws",
            Self::PluginGenerate => "plugin-generate",
            Self::PluginJob => "plugin-job",
            Self::Admin => "admin",
        }
    }

    pub(crate) fn is_plugin(self) -> bool {
        matches!(
            self,
            Self::PluginHttp
                | Self::PluginSse
                | Self::PluginWs
                | Self::PluginGenerate
                | Self::PluginJob
        )
    }

    pub(crate) fn supports_disconnect(self) -> bool {
        matches!(
            self,
            Self::Sse | Self::Ws | Self::Mixed | Self::PluginSse | Self::PluginGenerate
        )
    }

    pub(crate) fn generates(self) -> bool {
        matches!(
            self,
            Self::Http | Self::Retry | Self::Sse | Self::Ws | Self::Mixed | Self::PluginGenerate
        )
    }
}

pub(crate) struct Target {
    pub http: Client,
    pub auth: HeaderValue,
    pub admin_cookie: Option<HeaderValue>,
    pub gateway: String,
    pub provider: String,
    pub plan: upstream::Plan,
}

struct Verify<'a> {
    config: &'a Args,
    model: &'a str,
    response_id: String,
    item_id: String,
    sequence: usize,
    metadata: bool,
    start: Instant,
    timing: Timing,
    disconnect: bool,
    complete: bool,
}

impl<'a> Verify<'a> {
    fn new(config: &'a Args, model: &'a str, id: &str, start: Instant, disconnect: bool) -> Self {
        Self {
            config,
            model,
            response_id: format!("resp_{id}"),
            item_id: format!("msg_{id}"),
            sequence: 0,
            metadata: false,
            start,
            timing: Timing::default(),
            disconnect,
            complete: false,
        }
    }
}

impl Verify<'_> {
    fn response(&self, response: &Value) -> Check<()> {
        let output = &response["output"][0];
        let usage = &response["usage"];
        if response["id"] != self.response_id
            || response["model"] != self.model
            || response["status"] != "completed"
        {
            return Err("invalid_response".into());
        }
        if output["id"] != self.item_id
            || output["type"] != "message"
            || !response["output"]
                .as_array()
                .is_some_and(|items| items.len() == 1)
            || !matches_text(&output["content"][0]["text"], self.config.bytes)
        {
            return Err("invalid_output".into());
        }
        if usage["input_tokens"] != self.config.input_tokens
            || usage["output_tokens"] != self.config.output_tokens
            || usage["total_tokens"]
                != u64::from(self.config.input_tokens) + u64::from(self.config.output_tokens)
        {
            return Err("invalid_usage".into());
        }
        Ok(())
    }
}

fn status(response: &Response, code: u16, content_type: &str) -> Check<()> {
    if response.status().as_u16() != code {
        return Err(format!("http_{}", response.status().as_u16()));
    }
    let received = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next());
    if received != Some(content_type) {
        return Err("invalid_content_type".into());
    }
    Ok(())
}

fn matches_text(value: &Value, size: usize) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.len() == size && s.bytes().all(|byte| byte == b'x'))
}
