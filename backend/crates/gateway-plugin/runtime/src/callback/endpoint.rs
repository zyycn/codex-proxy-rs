//! 自定义端点按需消费当前请求的剩余输入，任务绑定交给实例资源端口

use bytes::Bytes;
use futures::{StreamExt as _, stream::BoxStream};
use gateway_admin::model::{AdminError, AdminErrorKind, plugin_provider::EndpointAccountBinding};
use gateway_core::{
    error::{ProviderError, ProviderErrorKind as Kind},
    operation::{HttpUpload, HttpUploadError},
    upstream::UpstreamSendState,
};
use gateway_plugin_sdk::{ErrorCode, PluginFault, call::provider::EndpointChunk};
use tokio::sync::Mutex;

use super::{CallResources, PluginCallbacks, denied, invalid, request_limits::too_large};
use crate::RpcReply;

impl PluginCallbacks {
    pub(crate) async fn endpoint_account(
        &self,
        key_id: &str,
        task: &str,
    ) -> Result<EndpointAccountBinding, ProviderError> {
        let state = UpstreamSendState::NotSent;
        self.provider_access()
            .map_err(|_| binding_error(Kind::ProviderInfrastructureUnavailable, state))?
            .endpoint_account(self.provider_owner(), key_id, task)
            .await
            .map_err(|error| resource_error(error, state))?
            .ok_or_else(|| binding_error(Kind::InvalidRequest, state))
    }

    pub(crate) async fn bind_endpoint_account(
        &self,
        key_id: &str,
        task: &str,
        account_id: &str,
        ttl_seconds: u64,
    ) -> Result<(), ProviderError> {
        // 插件已经报告完成，无法再假设该业务未发出
        let state = UpstreamSendState::Ambiguous;
        self.provider_access()
            .map_err(|_| binding_error(Kind::ProviderInfrastructureUnavailable, state))?
            .bind_endpoint_account(self.provider_owner(), key_id, task, account_id, ttl_seconds)
            .await
            .map_err(|error| resource_error(error, state))
    }

    pub(crate) async fn release_endpoint_account(
        &self,
        key_id: &str,
        task: &str,
        binding: &EndpointAccountBinding,
    ) -> Result<(), ProviderError> {
        let state = UpstreamSendState::Ambiguous;
        self.provider_access()
            .map_err(|_| binding_error(Kind::ProviderInfrastructureUnavailable, state))?
            .release_endpoint_account(self.provider_owner(), key_id, task, binding)
            .await
            .map_err(|error| resource_error(error, state))
    }
}

fn binding_error(kind: Kind, state: UpstreamSendState) -> ProviderError {
    ProviderError::new(kind, state).with_retry_prohibited()
}

fn resource_error(error: AdminError, state: UpstreamSendState) -> ProviderError {
    let kind = match error.kind() {
        AdminErrorKind::Unauthorized | AdminErrorKind::Forbidden => Kind::PermissionDenied,
        AdminErrorKind::Invalid | AdminErrorKind::NotFound | AdminErrorKind::Conflict => {
            if state == UpstreamSendState::NotSent {
                Kind::InvalidRequest
            } else {
                Kind::Protocol
            }
        }
        _ => Kind::ProviderInfrastructureUnavailable,
    };
    binding_error(kind, state).with_source(error)
}

pub(super) struct EndpointInput(Mutex<Result<Option<Reader>, PluginFault>>);

struct Reader {
    upload: BoxStream<'static, Result<Bytes, HttpUploadError>>,
    remaining: Bytes,
    websocket: bool,
}

impl EndpointInput {
    pub(super) fn new(upload: Option<&HttpUpload>, websocket: bool) -> Result<Self, PluginFault> {
        let reader = if let Some(source) = upload {
            let upload = source.take().ok_or_else(|| {
                PluginFault::new(ErrorCode::Conflict, "endpoint input is already in use")
            })?;
            Some(Reader {
                upload,
                remaining: Bytes::new(),
                websocket,
            })
        } else {
            None
        };
        Ok(Self(Mutex::new(Ok(reader))))
    }

    pub(super) fn close(&self) {
        if let Ok(mut state) = self.0.try_lock() {
            *state = Ok(None);
        }
    }
}

impl Reader {
    async fn next(&mut self) -> Result<Option<Vec<u8>>, PluginFault> {
        if self.remaining.is_empty() {
            self.remaining = match self.upload.next().await {
                None => return Ok(None),
                Some(Ok(bytes)) => bytes,
                Some(Err(HttpUploadError::Invalid(_))) => return Err(invalid()),
                Some(Err(HttpUploadError::TooLarge)) => return Err(too_large()),
            };
        }
        let chunk = if self.websocket {
            // WebSocket 的每个上传块恰好是一条消息，不能拆分或合并
            let bytes = std::mem::take(&mut self.remaining);
            let Some((&kind, body)) = bytes.split_first() else {
                return Err(invalid());
            };
            if body.len() > EndpointChunk::MAX_BYTES {
                return Err(too_large());
            }
            match kind {
                1 => EndpointChunk::Text(String::from_utf8(body.to_vec()).map_err(|_| invalid())?),
                2 => EndpointChunk::Binary(body.to_vec()),
                _ => return Err(invalid()),
            }
        } else {
            // HTTP 保持原始字节顺序，大块先分次发完再轮询上传流
            let size = self.remaining.len().min(EndpointChunk::MAX_BYTES);
            EndpointChunk::Data(self.remaining.split_to(size).to_vec())
        };
        chunk.encode().map(Some).map_err(|_| invalid())
    }
}

pub(super) async fn read(
    call: &CallResources,
    params: serde_json::Value,
    payload: &[u8],
) -> Result<RpcReply, PluginFault> {
    if params != serde_json::json!({}) || !payload.is_empty() {
        return Err(invalid());
    }
    let input = call.scope.endpoint.as_ref().ok_or_else(denied)?;
    let mut state = input
        .0
        .try_lock()
        .map_err(|_| PluginFault::new(ErrorCode::Conflict, "endpoint read is in progress"))?;
    // 活跃读取独占上传流。RPC 结束可以直接中止任务，即使响应仍在消费也会释放客户端输入
    let payload = match state.as_mut().map_err(|error| error.clone())?.take() {
        None => Vec::new(),
        Some(mut reader) => {
            let result = tokio::select! {
                biased;
                () = call.cancellation.cancelled() => Err(PluginFault::new(ErrorCode::Cancelled, "endpoint read cancelled")),
                result = tokio::time::timeout(call.timeout()?, reader.next()) => result.unwrap_or_else(|_| {
                    Err(PluginFault::new(ErrorCode::Timeout, "endpoint read timed out"))
                }),
            };
            match result {
                Ok(Some(bytes)) => {
                    call.check_dispatch(false)?;
                    *state = Ok(Some(reader));
                    bytes
                }
                Ok(None) => Vec::new(),
                Err(fault) => {
                    // 上传错误是终态，再次读取不能跳过损坏片段或误报 EOF
                    *state = Err(fault.clone());
                    return Err(fault);
                }
            }
        }
    };
    Ok(RpcReply {
        result: serde_json::json!({}),
        payload,
    })
}
