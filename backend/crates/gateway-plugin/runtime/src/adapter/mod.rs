//! 将插件贡献适配为宿主认证、目录、策略、管理与执行能力

use gateway_admin::model::{AdminError, problem::RuntimeError};
use gateway_plugin_sdk::{Capability, Stage};
use serde::de::DeserializeOwned;

use crate::RpcSession;

pub(super) mod catalog;
pub(super) mod command_line;
pub(super) mod frontend_authentication;
pub(super) mod management;
pub(super) mod middleware;
pub(super) mod observer;
pub(super) mod policy;
pub(super) mod provider;
pub(super) mod scope;
pub(super) mod upstream_adapter;

const MAXIMUM_REGISTRATION_BYTES: usize = 64 * 1024;

/// 能力注册只限制 JSON 载荷，条目数量和引用关系由各适配器校验
async fn read_registration<T: DeserializeOwned>(
    session: &RpcSession,
    method: &'static str,
    capability: Capability,
) -> Result<T, AdminError> {
    let reply = session
        .call(
            method,
            session.context(Stage::Registration, session.budget(Stage::Registration)),
            serde_json::json!({}),
            Vec::new(),
        )
        .await
        .map_err(|_| RuntimeError::CapabilityRegistrationFailed {
            field: capability.identifier().to_owned(),
        })?;
    let bytes = reply.payload.len();
    if bytes > MAXIMUM_REGISTRATION_BYTES {
        return Err(RuntimeError::RegistrationTooLarge {
            field: capability.identifier().to_owned(),
            bytes,
            limit: MAXIMUM_REGISTRATION_BYTES,
        }
        .into());
    }
    serde_json::from_slice(&reply.payload).map_err(|_| {
        RuntimeError::InvalidCapabilityRegistration {
            field: capability.identifier().to_owned(),
        }
        .into()
    })
}

/// 公共 RPC 上下文统一投影入口快照，不按能力版本裁剪字段
pub(crate) fn request_context(
    request: Option<&gateway_core::engine::extensions::RequestContext>,
) -> Option<std::sync::Arc<gateway_plugin_sdk::RequestContext>> {
    request.map(|request| {
        request.projection(|request| gateway_plugin_sdk::RequestContext {
            method: request.method.clone(),
            uri: request.uri.clone(),
            http_version: request.http_version.clone(),
            headers: request
                .headers
                .iter()
                .map(
                    |header| gateway_plugin_sdk::call::middleware::MiddlewareHeader {
                        name: header.name().to_owned(),
                        value: header.value().to_vec(),
                    },
                )
                .collect(),
            peer_addr: request.peer_addr.map(|address| address.to_string()),
            client_ip: request.client_ip.map(|address| address.to_string()),
        })
    })
}
