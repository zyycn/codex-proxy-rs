//! 宿主回调的控制参数与二进制载荷编解码

use super::{HostClient, SessionError};
use crate::{ErrorCode, PluginFault};
use serde::{Serialize, de::DeserializeOwned};

pub(super) async fn payload_call<T: Serialize, R: DeserializeOwned>(
    host: &HostClient,
    method: &str,
    query: T,
) -> Result<R, PluginFault> {
    let body = serde_json::to_vec(&query).map_err(|_| invalid())?;
    let (metadata, payload): (serde_json::Value, _) =
        callback(host, method, serde_json::json!({}), body).await?;
    if metadata != serde_json::json!({}) {
        return Err(invalid());
    }
    serde_json::from_slice(&payload).map_err(|_| invalid())
}

pub(super) async fn control_call<T: Serialize, R: DeserializeOwned>(
    host: &HostClient,
    method: &str,
    request: T,
) -> Result<R, PluginFault> {
    let (result, payload) = callback(host, method, request, Vec::new()).await?;
    if !payload.is_empty() {
        return Err(invalid());
    }
    Ok(result)
}

pub(super) async fn callback<T: Serialize, R: DeserializeOwned>(
    host: &HostClient,
    method: &str,
    request: T,
    body: Vec<u8>,
) -> Result<(R, Vec<u8>), PluginFault> {
    let reply = host
        .call(
            method,
            serde_json::to_value(request).map_err(|_| invalid())?,
            body,
        )
        .await
        .map_err(SessionError::into_plugin_fault)?;
    Ok((
        serde_json::from_value(reply.result).map_err(|_| invalid())?,
        reply.payload,
    ))
}

pub(super) async fn empty_callback<T: Serialize>(
    host: &HostClient,
    method: &str,
    request: T,
    body: Vec<u8>,
) -> Result<(), PluginFault> {
    let (metadata, payload): (serde_json::Value, _) = callback(host, method, request, body).await?;
    if metadata != serde_json::json!({}) || !payload.is_empty() {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn invalid() -> PluginFault {
    PluginFault::new(ErrorCode::InvalidInput, "invalid host callback payload")
}
