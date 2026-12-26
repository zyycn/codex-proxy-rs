//! 原连接委托帧，握手元数据与实际业务文本分离，委托方不持有第二条可复用连接

mod client;
mod owner;

use std::{
    io,
    time::{Duration, SystemTime},
};

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use gateway_core::upstream::SocketLink;
use serde::{Deserialize, Serialize};

use super::pool::CodexWebSocketConnectionMetadata;
use crate::transport::{
    diagnostics::CodexUpstreamDiagnostics, protocol::responses::SocketLocation,
    response_meta::CodexResponseMetadata,
};

pub(super) use client::{open, pump};

const PREPARE_TIMEOUT: Duration = Duration::from_secs(15);
const SENT: &[u8] = b"sent";
const REJECTED: &[u8] = b"not_sent";
pub(super) const RETAIN: &[u8] = b"retain";
const RETAINED: &[u8] = b"retained";
const CONTROL_SENT: &[u8] = b"control_sent";
const EVENT: u8 = 1;
const CONTROL: u8 = 2;
const CLOSED: u8 = 3;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    logical_key: String,
    response_id: String,
    search: Option<bool>,
    bound: bool,
    deadline: Option<SystemTime>,
}

#[derive(Serialize, Deserialize)]
struct Opening {
    next: SocketLocation,
    max_message_bytes: Option<usize>,
    models_etag: Option<String>,
    reasoning_included: bool,
    headers: Vec<(String, Vec<u8>)>,
    diagnostics: CodexUpstreamDiagnostics,
}

impl Opening {
    // 只传复用时仍有效的握手快照，Cookie 留在原连接持有者
    fn from_metadata(next: SocketLocation, meta: &CodexWebSocketConnectionMetadata) -> Self {
        Self {
            next,
            max_message_bytes: meta.max_message_bytes,
            models_etag: meta.response_metadata.models_etag.clone(),
            reasoning_included: meta.response_metadata.reasoning_included,
            headers: meta
                .response_metadata
                .client_headers
                .iter()
                .map(|(name, value)| (name.clone(), value.to_vec()))
                .collect(),
            diagnostics: meta.diagnostics.clone(),
        }
    }

    fn into_metadata(self) -> CodexWebSocketConnectionMetadata {
        CodexWebSocketConnectionMetadata {
            max_message_bytes: self.max_message_bytes,
            routing_affinity: None,
            turn_state: None,
            set_cookie_headers: Vec::new(),
            rate_limit_headers: Vec::new(),
            diagnostics: self.diagnostics,
            response_metadata: CodexResponseMetadata {
                models_etag: self.models_etag,
                reasoning_included: self.reasoning_included,
                client_headers: self
                    .headers
                    .into_iter()
                    .map(|(name, value)| (name, value.into()))
                    .collect(),
            },
        }
    }
}

async fn read(link: &mut SocketLink) -> io::Result<Bytes> {
    link.receive
        .next()
        .await
        .ok_or(io::ErrorKind::UnexpectedEof)?
}

async fn send(link: &mut SocketLink, kind: u8, body: &[u8]) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(body.len() + 1);
    bytes.push(kind);
    bytes.extend_from_slice(body);
    link.send.send(bytes.into()).await
}
