//! 复用管理端队列路由，分派、读取和关闭都在同一父调用内完成

use super::{HttpBody, HttpFrame, HttpRequest, Queues};
use crate::{
    ErrorCode, PluginFault,
    call::{
        middleware::{MiddlewareHeader, http::Version},
        queues::{QueueQuery, QueueSnapshot},
    },
};
use serde::Deserialize;

// 最多 200 个 128 字节 ID，给 JSON 转义和各池计数留出空间，限制中间件改写后的正文
const MAX_RESPONSE_BYTES: usize = 256 * 1024;

impl Queues<'_> {
    /// 在服务模式下查询账号与 Key 的队列及租约计数
    ///
    /// # Errors
    /// 查询数量越界、宿主未提供 HTTP 路由、管理接口失败或响应无效时返回错误
    pub async fn snapshot(self, query: QueueQuery) -> Result<QueueSnapshot, PluginFault> {
        if !(1..=200).contains(&(query.account_ids.len() + query.client_key_ids.len())) {
            return Err(PluginFault::new(
                ErrorCode::InvalidInput,
                "账号和 Key 的 ID 数量合计须为 1 到 200 个",
            ));
        }
        let request = HttpRequest {
            settings: serde_json::Value::Null,
            method: "POST".into(),
            uri: "/api/admin/queues".into(),
            version: Version::Http11,
            headers: vec![MiddlewareHeader {
                name: "content-type".into(),
                value: b"application/json".to_vec(),
            }],
            timeout_ms: self
                .0
                .remaining_budget()
                .map(|remaining| u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX)),
            body: HttpBody::from_bytes(
                serde_json::to_vec(&query)
                    .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "队列查询参数无效"))?,
            ),
        };
        let mut response = self.0.admin().dispatch(request).await?;
        let bytes = match read_body(&mut response.body).await {
            Ok(bytes) => bytes,
            Err(error) => {
                let _ = response.body.close().await;
                return Err(error);
            }
        };
        decode(response.status, &bytes, &query)
    }
}

async fn read_body(body: &mut HttpBody) -> Result<Vec<u8>, PluginFault> {
    let mut bytes = Vec::new();
    while let Some(frame) = body.read().await? {
        if let HttpFrame::Data(data) = frame {
            if data.len() > MAX_RESPONSE_BYTES - bytes.len() {
                return Err(PluginFault::new(
                    ErrorCode::Capacity,
                    "队列响应超出大小限制",
                ));
            }
            bytes.extend_from_slice(&data);
        }
    }
    Ok(bytes)
}

#[derive(Deserialize)]
struct Envelope {
    code: u32,
    message: String,
    data: serde_json::Value,
}

fn decode(status: u16, bytes: &[u8], query: &QueueQuery) -> Result<QueueSnapshot, PluginFault> {
    let invalid = || {
        let message = match status {
            404 | 405 | 501 => "宿主队列接口不可用",
            _ => "队列接口响应无效",
        };
        let mut error = PluginFault::new(ErrorCode::Fault, message);
        error.http_status = Some(status);
        error
    };
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if status != 200 || envelope.code != 200 {
        let mut error = PluginFault::new(ErrorCode::Rejected, envelope.message);
        error.http_status = Some(status);
        error.details = Some(serde_json::json!({"code": envelope.code, "data": envelope.data}));
        return Err(error);
    }
    let snapshot: QueueSnapshot = serde_json::from_value(envelope.data).map_err(|_| invalid())?;
    if !snapshot
        .accounts
        .iter()
        .map(|row| &row.account_id)
        .eq(&query.account_ids)
        || !snapshot
            .client_keys
            .iter()
            .map(|row| &row.client_key_id)
            .eq(&query.client_key_ids)
    {
        return Err(invalid());
    }
    Ok(snapshot)
}
