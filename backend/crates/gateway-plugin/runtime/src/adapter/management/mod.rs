//! 插件管理页面资源读取、请求转发与响应解码

mod callback;
mod registration;
mod validation;

use std::{collections::BTreeMap, sync::Arc};

use gateway_admin::model::{
    AdminError,
    plugins::management::{
        PluginManagementRequest, PluginManagementResponse, PluginManagementView,
    },
    problem::RuntimeError,
};
use gateway_plugin_sdk::{
    Stage,
    call::management::{ManagementRequest, ManagementResponse, ManagementRoute},
};

use crate::{RpcLimits, RpcReply, RpcSession, callback::PluginCallbacks};

pub(crate) use registration::prepare;

const MAXIMUM_API_BODY_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
pub(crate) struct ManagementEntry {
    pub(crate) view: PluginManagementView,
    routes: Vec<ManagementRoute>,
    resources: BTreeMap<String, Arc<[u8]>>,
    session: Arc<RpcSession>,
    callbacks: Arc<PluginCallbacks>,
}

impl ManagementEntry {
    pub(crate) fn resource(
        &self,
        path: &str,
        public: bool,
    ) -> Result<PluginManagementResponse, AdminError> {
        let resource = self
            .view
            .resources
            .iter()
            .find(|resource| resource.path == path && (!public || resource.public))
            .ok_or(RuntimeError::ResourceMissing)?;
        let body = self
            .resources
            .get(path)
            .ok_or(RuntimeError::ResourceMissing)?;
        Ok(PluginManagementResponse {
            status: 200,
            content_type: resource.content_type.clone(),
            headers: Vec::new(),
            body: body.clone(),
        })
    }

    pub(crate) async fn handle(
        &self,
        request: PluginManagementRequest,
        limits: RpcLimits,
    ) -> Result<PluginManagementResponse, AdminError> {
        let route = self
            .routes
            .iter()
            .find(|route| route.method == request.method && route.path == request.path)
            .ok_or(RuntimeError::RouteMissing)?;
        if request.body.len() > MAXIMUM_API_BODY_BYTES
            || request.query.len() > 8192
            || request.query.bytes().any(|byte| byte.is_ascii_control())
            || request
                .content_type
                .as_ref()
                .is_some_and(|value| !route.request_content_types.contains(value))
            || (!request.body.is_empty() && request.content_type.is_none())
            || (matches!(route.method.as_str(), "GET" | "HEAD") && !request.body.is_empty())
        {
            return Err(RuntimeError::InvalidRequest.into());
        }
        let params = serde_json::to_value(ManagementRequest {
            method: request.method,
            path: request.path,
            query: request.query,
            content_type: request.content_type,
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
        })
        .map_err(|_| RuntimeError::RequestEncodingFailed)?;
        let mut context = self
            .session
            .context(Stage::Management, self.session.budget(Stage::Management));
        context.request = crate::adapter::request_context(request.request_context.as_deref());
        context.request_id = Some(request.request_id);
        let _scope = self
            .callbacks
            .prepare_management(&context, None, request.request_context)
            .map_err(|_| RuntimeError::InvalidCallbackScope)?;
        let reply = self
            .session
            .call(
                gateway_plugin_sdk::client::methods::MANAGEMENT_HANDLE.name(),
                context,
                params,
                request.body,
            )
            .await
            .map_err(|_| RuntimeError::ManagementResultUnknown)?;
        decode_response(reply, &route.response_content_types, limits)
    }
}

// 管理 API 与公开回调共用类型和正文预算校验，完整响应头由 HTTP 入口解码
fn decode_response(
    reply: RpcReply,
    allowed_content_types: &[String],
    limits: RpcLimits,
) -> Result<PluginManagementResponse, AdminError> {
    let response: ManagementResponse =
        serde_json::from_value(reply.result).map_err(|_| RuntimeError::InvalidResponseMetadata)?;
    if !(200..=599).contains(&response.status)
        || !allowed_content_types.contains(&response.content_type)
        || reply.payload.len() > MAXIMUM_API_BODY_BYTES.min(limits.maximum_buffered_body_bytes)
        || (matches!(response.status, 204 | 304) && !reply.payload.is_empty())
    {
        return Err(RuntimeError::InvalidResponse.into());
    }
    Ok(PluginManagementResponse {
        status: response.status,
        content_type: response.content_type,
        headers: response
            .headers
            .into_iter()
            .map(|header| {
                gateway_core::engine::middleware::MiddlewareHeader::new(
                    header.name,
                    header.value.into(),
                )
            })
            .collect(),
        body: reply.payload.into(),
    })
}
