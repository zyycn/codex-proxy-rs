//! 错误分类与详情使用 JSON，上游响应头值和正文按声明顺序直接传输

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncRead;

use crate::{ErrorCode, FaultResponse, FrameError, PluginFault, SendState, http::MiddlewareHeader};

use super::{json::encode_json, read_payload};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FaultData<'a> {
    code: ErrorCode,
    send_state: SendState,
    http_status: Option<u16>,
    message: Cow<'a, str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "crate::error::deserialize_details")]
    details: Option<Cow<'a, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    response: Option<ResponseLayout<'a>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResponseLayout<'a> {
    status: u16,
    content_type_bytes: Option<usize>,
    headers: Vec<HeaderLayout<'a>>,
    body_bytes: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderLayout<'a> {
    name: Cow<'a, str>,
    value_bytes: usize,
}

impl ResponseLayout<'_> {
    fn check_length(&self, total: usize) -> Result<(), FrameError> {
        let after_type = total.checked_sub(self.content_type_bytes.unwrap_or(0));
        let body = self.headers.iter().try_fold(
            after_type.ok_or(FrameError::Length)?,
            |remaining, header| {
                remaining
                    .checked_sub(header.value_bytes)
                    .ok_or(FrameError::Length)
            },
        )?;
        if body != self.body_bytes {
            return Err(FrameError::Length);
        }
        Ok(())
    }
}

pub(super) fn encode(fault: &PluginFault) -> serde_json::Result<Vec<u8>> {
    let response = fault.response.as_ref().map(|value| ResponseLayout {
        status: value.status,
        content_type_bytes: value.content_type.as_ref().map(Vec::len),
        headers: value
            .headers
            .iter()
            .map(|header| HeaderLayout {
                name: Cow::Borrowed(&header.name),
                value_bytes: header.value.len(),
            })
            .collect(),
        body_bytes: value.body.len(),
    });
    let mut wire = FaultData {
        code: fault.code,
        send_state: fault.send_state,
        http_status: fault.http_status,
        message: Cow::Borrowed(&fault.message),
        details: fault.details.as_ref().map(Cow::Borrowed),
        response,
    };
    match encode_json(&wire) {
        // 错误详情无法编码时保留拒绝决定、发送事实、错误消息和上游响应
        Err(_) if wire.details.is_some() => {
            wire.details = None;
            encode_json(&wire)
        }
        result => result,
    }
}

impl FaultData<'_> {
    pub(super) async fn finish<R: AsyncRead + Unpin>(
        self,
        reader: &mut R,
        remaining: usize,
    ) -> Result<PluginFault, FrameError> {
        let response = match self.response {
            Some(layout) => {
                layout.check_length(remaining)?;
                let content_type = match layout.content_type_bytes {
                    Some(bytes) => Some(read_payload(reader, bytes).await?),
                    None => None,
                };
                let mut headers = Vec::with_capacity(layout.headers.len());
                for header in layout.headers {
                    headers.push(MiddlewareHeader {
                        name: header.name.into_owned(),
                        value: read_payload(reader, header.value_bytes).await?,
                    });
                }
                Some(Box::new(FaultResponse {
                    status: layout.status,
                    content_type,
                    headers,
                    body: read_payload(reader, layout.body_bytes).await?,
                }))
            }
            None if remaining == 0 => None,
            None => return Err(FrameError::Length),
        };
        Ok(PluginFault {
            code: self.code,
            send_state: self.send_state,
            http_status: self.http_status,
            message: self.message.into_owned(),
            details: self.details.map(Cow::into_owned),
            response,
        })
    }
}
