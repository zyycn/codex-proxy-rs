//! 独立平台服务端点的请求、输入分块和响应事件，原始字节不进入 JSON 元数据

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{OperationId, ProviderCredential, ProviderPrice};
use crate::call::{
    model::{
        ExecutionEncodingError, MAX_EXECUTION_PAYLOAD_BYTES, Usage,
        codec::{pack, unpack, validate_provider_data},
    },
    upstream_adapter,
};

/// 宿主为当前端点调用选定的账号，不含账号的操作不会携带此字段
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointCredential {
    pub account_id: String,
    pub authentication_kind: String,
    pub credential_revision: u64,
    pub credential: ProviderCredential,
}

/// 本次路由和授权已确定的端点请求，已读取的正文从调用载荷取得
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointRequest {
    pub provider_id: String,
    pub operation: OperationId,
    pub method: String,
    pub path: String,
    pub parameters: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(with = "crate::http::pairs")]
    pub headers: Vec<(String, Vec<u8>)>,
    #[serde(default)]
    pub websocket: bool,
    pub client_key_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<EndpointCredential>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<ProviderPrice>,
    /// 其余正文或后续 WebSocket 消息通过当前调用的 host.endpoints().read() 获取
    #[serde(default)]
    pub streaming: bool,
}

impl EndpointRequest {
    /// 与标准平台请求共用分段协议，宿主独立检查请求体预算
    ///
    /// # Errors
    /// 元数据无法序列化或分段超过协议长度时返回错误
    pub fn encode(self, body: Vec<u8>) -> Result<Vec<u8>, ExecutionEncodingError> {
        upstream_adapter::encode_request(self, body)
    }

    /// 分离端点元数据与已读取的原始正文
    ///
    /// # Errors
    /// 请求合同、标识或分段边界无效时返回错误
    pub fn decode(bytes: &[u8]) -> Result<(Self, Vec<u8>), ExecutionEncodingError> {
        upstream_adapter::decode_request(bytes)
    }
}

/// HTTP 正文分块，或一条完整的 WebSocket 文本或二进制消息
#[derive(Clone, PartialEq, Eq)]
pub enum EndpointChunk {
    Data(Vec<u8>),
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChunkKind {
    Data,
    Text,
    Binary,
}

const INPUT_PREFIX: [u8; 4] = *b"GPC1";
const EVENT_PREFIX: [u8; 4] = *b"GPS1";

impl EndpointChunk {
    /// 单个 HTTP 分块或 WebSocket 消息的字节上限，为双向封头及类型元数据预留 64 字节
    pub const MAX_BYTES: usize = MAX_EXECUTION_PAYLOAD_BYTES - 64;

    /// 编码一条输入分块，空消息也带有封头，空载荷留给读取结束
    ///
    /// # Errors
    /// 分块超过 [Self::MAX_BYTES] 或封头编码失败时返回错误
    pub fn encode(self) -> Result<Vec<u8>, ExecutionEncodingError> {
        let (kind, payload) = self.into_parts()?;
        pack(INPUT_PREFIX, &kind, [payload])
    }

    /// 解码宿主返回的非空输入载荷
    ///
    /// # Errors
    /// 封头、分段、大小或文本编码无效时返回错误
    pub fn decode(bytes: &[u8]) -> Result<Self, ExecutionEncodingError> {
        let (kind, [payload]) = unpack(INPUT_PREFIX, bytes)?;
        Self::from_parts(kind, payload)
    }

    fn check_size(payload: &[u8]) -> Result<(), ExecutionEncodingError> {
        if payload.len() > Self::MAX_BYTES {
            return Err(ExecutionEncodingError);
        }
        Ok(())
    }

    fn into_parts(self) -> Result<(ChunkKind, Vec<u8>), ExecutionEncodingError> {
        let (kind, payload) = match self {
            Self::Data(bytes) => (ChunkKind::Data, bytes),
            Self::Text(text) => (ChunkKind::Text, text.into_bytes()),
            Self::Binary(bytes) => (ChunkKind::Binary, bytes),
        };
        Self::check_size(&payload)?;
        Ok((kind, payload))
    }

    fn from_parts(kind: ChunkKind, payload: &[u8]) -> Result<Self, ExecutionEncodingError> {
        Self::check_size(payload)?;
        match kind {
            ChunkKind::Data => Ok(Self::Data(payload.to_vec())),
            ChunkKind::Text => String::from_utf8(payload.to_vec())
                .map(Self::Text)
                .map_err(|_| ExecutionEncodingError),
            ChunkKind::Binary => Ok(Self::Binary(payload.to_vec())),
        }
    }
}

/// 端点响应流，可省略响应头，完成事件携带本次调用的结算事实
#[derive(Clone, PartialEq, Eq)]
pub enum EndpointEvent {
    Head {
        status: u16,
        headers: Vec<(String, Vec<u8>)>,
    },
    Chunk(EndpointChunk),
    Complete {
        cost_usd: Option<String>,
        binding: Option<String>,
        usage: Option<Usage>,
        /// 平台自行筛选的业务观测对象，不参与计价或任务绑定
        provider_data: Option<Box<serde_json::Value>>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Metadata {
    Head {
        status: u16,
        #[serde(with = "crate::http::pairs")]
        headers: Vec<(String, Vec<u8>)>,
    },
    Chunk {
        format: ChunkKind,
    },
    Complete {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binding: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<Box<serde_json::Value>>,
    },
}

impl EndpointEvent {
    /// 创建不附带费用、任务绑定、用量或业务数据的完成事件，缺省费用不代表免费
    #[must_use]
    pub const fn complete() -> Self {
        Self::Complete {
            cost_usd: None,
            binding: None,
            usage: None,
            provider_data: None,
        }
    }

    /// 为完成事件填写十进制美元金额，保留绑定与用量，免费时显式传入 "0"
    ///
    /// # Errors
    /// 响应头和正文分块不能携带结算信息
    pub fn report_cost_usd(
        mut self,
        cost: impl Into<String>,
    ) -> Result<Self, ExecutionEncodingError> {
        let Self::Complete { cost_usd, .. } = &mut self else {
            return Err(ExecutionEncodingError);
        };
        *cost_usd = Some(cost.into());
        Ok(self)
    }

    /// 为完成事件填写平台业务数据，保留费用、用量和任务绑定
    ///
    /// # Errors
    /// 仅完成事件可携带 JSON 对象，紧凑编码后最多 32 KiB
    pub fn with_provider_data(
        mut self,
        data: serde_json::Value,
    ) -> Result<Self, ExecutionEncodingError> {
        let Self::Complete { provider_data, .. } = &mut self else {
            return Err(ExecutionEncodingError);
        };
        validate_provider_data(&data)?;
        *provider_data = Some(Box::new(data));
        Ok(self)
    }

    /// 将事件元数据与原始字节分别写入同一个有界封套
    ///
    /// # Errors
    /// 业务对象无效、元数据无法序列化、分块超过 [EndpointChunk::MAX_BYTES] 或事件超过执行载荷预算时返回错误
    pub fn encode(self) -> Result<Vec<u8>, ExecutionEncodingError> {
        let (metadata, payload) = match self {
            Self::Head { status, headers } => (Metadata::Head { status, headers }, Vec::new()),
            Self::Chunk(chunk) => {
                let (format, payload) = chunk.into_parts()?;
                (Metadata::Chunk { format }, payload)
            }
            Self::Complete {
                cost_usd,
                binding,
                usage,
                provider_data,
            } => {
                if let Some(data) = &provider_data {
                    validate_provider_data(data)?;
                }
                (
                    Metadata::Complete {
                        cost_usd,
                        binding,
                        usage,
                        provider_data,
                    },
                    Vec::new(),
                )
            }
        };
        pack(EVENT_PREFIX, &metadata, [payload])
    }

    /// 校验单个响应事件，响应头和完成事件不接受附加正文
    ///
    /// # Errors
    /// 封头、分段、大小、类型或文本编码无效时返回错误
    pub fn decode(bytes: &[u8]) -> Result<Self, ExecutionEncodingError> {
        let (metadata, [payload]) = unpack(EVENT_PREFIX, bytes)?;
        match metadata {
            Metadata::Head { status, headers } if payload.is_empty() => {
                Ok(Self::Head { status, headers })
            }
            Metadata::Chunk { format } => {
                EndpointChunk::from_parts(format, payload).map(Self::Chunk)
            }
            Metadata::Complete {
                cost_usd,
                binding,
                usage,
                provider_data,
            } if payload.is_empty() => Ok(Self::Complete {
                cost_usd,
                binding,
                usage,
                provider_data,
            }),
            _ => Err(ExecutionEncodingError),
        }
    }
}
