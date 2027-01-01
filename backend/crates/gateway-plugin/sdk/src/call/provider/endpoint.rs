//! 独立平台服务端点的请求、输入分块和响应事件，原始字节不进入 JSON 元数据

use std::{collections::BTreeMap, time::Duration};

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

/// 宿主在端点流正常结束后执行的账号绑定操作
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", try_from = "BindingInput")]
pub enum EndpointBinding {
    /// 仅用于 schedule 端点，有效期为 1 到 u32::MAX 秒，重复绑定同一账号不续期
    Bind { task_id: String, ttl_seconds: u64 },
    /// 仅释放当前 bound 调用使用的绑定，由宿主确定绑定身份
    Release,
}

// 空结构体让 serde 拒绝在释放操作中指定任务或有效期
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum BindingInput {
    Bind { task_id: String, ttl_seconds: u64 },
    Release {},
}

impl TryFrom<BindingInput> for EndpointBinding {
    type Error = ExecutionEncodingError;

    fn try_from(input: BindingInput) -> Result<Self, Self::Error> {
        let action = match input {
            BindingInput::Bind {
                task_id,
                ttl_seconds,
            } => Self::Bind {
                task_id,
                ttl_seconds,
            },
            BindingInput::Release {} => Self::Release,
        };
        action.validate()?;
        Ok(action)
    }
}

impl EndpointBinding {
    fn validate(&self) -> Result<(), ExecutionEncodingError> {
        if let Self::Bind {
            task_id,
            ttl_seconds,
        } = self
            && (!(1..=u64::from(u32::MAX)).contains(ttl_seconds)
                || task_id.trim().is_empty()
                || task_id.chars().any(char::is_control))
        {
            return Err(ExecutionEncodingError);
        }
        Ok(())
    }
}

/// 绑定成功后才交付的单帧 HTTP 响应。正文走事件的原始字节段，不写入元数据
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundResponse {
    pub status: u16,
    #[serde(with = "crate::http::pairs")]
    pub headers: Vec<(String, Vec<u8>)>,
    #[serde(skip)]
    pub body: Vec<u8>,
}

impl BoundResponse {
    fn validate(&self, binding: Option<&EndpointBinding>) -> Result<(), ExecutionEncodingError> {
        if !matches!(binding, Some(EndpointBinding::Bind { .. }))
            || !(200..=599).contains(&self.status)
            || (matches!(self.status, 204 | 205 | 304) && !self.body.is_empty())
        {
            return Err(ExecutionEncodingError);
        }
        EndpointChunk::check_size(&self.body)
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
        binding: Option<EndpointBinding>,
        /// 仅用于 HTTP 任务创建，必须是本次调用的唯一事件
        bound_response: Option<Box<BoundResponse>>,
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
        binding: Option<EndpointBinding>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bound_response: Option<Box<BoundResponse>>,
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
            bound_response: None,
            usage: None,
            provider_data: None,
        }
    }

    /// 将任务绑定到本次 schedule 调用选定的账号，替换已有的绑定操作
    ///
    /// # Errors
    /// 仅未附带绑定响应的完成事件可绑定。任务 ID 不能全为空白或含控制字符，有效期须为 1 到 u32::MAX 的整秒数
    pub fn bind_account(
        self,
        task_id: impl Into<String>,
        ttl: Duration,
    ) -> Result<Self, ExecutionEncodingError> {
        if ttl.subsec_nanos() != 0 {
            return Err(ExecutionEncodingError);
        }
        self.with_binding(EndpointBinding::Bind {
            task_id: task_id.into(),
            ttl_seconds: ttl.as_secs(),
        })
    }

    /// 将 HTTP 响应随任务绑定一起提交。不要在此之前发送 Head 或 Chunk
    ///
    /// # Errors
    /// 必须先调用 [Self::bind_account]，状态码与正文须符合 HTTP 及单帧限制
    pub fn with_bound_response(
        mut self,
        status: u16,
        headers: Vec<(String, Vec<u8>)>,
        body: Vec<u8>,
    ) -> Result<Self, ExecutionEncodingError> {
        let Self::Complete {
            binding,
            bound_response,
            ..
        } = &mut self
        else {
            return Err(ExecutionEncodingError);
        };
        let response = BoundResponse {
            status,
            headers,
            body,
        };
        response.validate(binding.as_ref())?;
        *bound_response = Some(Box::new(response));
        Ok(self)
    }

    /// 请求释放本次 bound 调用使用的绑定，替换已有的绑定操作
    ///
    /// # Errors
    /// 仅未附带绑定响应的完成事件可释放绑定
    pub fn release_binding(self) -> Result<Self, ExecutionEncodingError> {
        self.with_binding(EndpointBinding::Release)
    }

    fn with_binding(mut self, action: EndpointBinding) -> Result<Self, ExecutionEncodingError> {
        let Self::Complete {
            binding,
            bound_response,
            ..
        } = &mut self
        else {
            return Err(ExecutionEncodingError);
        };
        action.validate()?;
        if bound_response.is_some() {
            return Err(ExecutionEncodingError);
        }
        *binding = Some(action);
        Ok(self)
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
    /// 绑定或业务对象无效、元数据无法序列化、分块超过 [EndpointChunk::MAX_BYTES] 或事件超过执行载荷预算时返回错误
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
                mut bound_response,
                usage,
                provider_data,
            } => {
                if let Some(action) = &binding {
                    action.validate()?;
                }
                if let Some(data) = &provider_data {
                    validate_provider_data(data)?;
                }
                let payload = if let Some(response) = &mut bound_response {
                    response.validate(binding.as_ref())?;
                    std::mem::take(&mut response.body)
                } else {
                    Vec::new()
                };
                (
                    Metadata::Complete {
                        cost_usd,
                        binding,
                        bound_response,
                        usage,
                        provider_data,
                    },
                    payload,
                )
            }
        };
        pack(EVENT_PREFIX, &metadata, [payload])
    }

    /// 校验单个响应事件，只有正文分块和显式绑定响应可携带原始字节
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
                mut bound_response,
                usage,
                provider_data,
            } => {
                if let Some(response) = &mut bound_response {
                    response.body = payload.to_vec();
                    response.validate(binding.as_ref())?;
                } else if !payload.is_empty() {
                    return Err(ExecutionEncodingError);
                }
                Ok(Self::Complete {
                    cost_usd,
                    binding,
                    bound_response,
                    usage,
                    provider_data,
                })
            }
            _ => Err(ExecutionEncodingError),
        }
    }
}
