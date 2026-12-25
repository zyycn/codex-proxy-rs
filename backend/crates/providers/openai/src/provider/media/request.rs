//! 媒体请求的统一准入、选号和生命周期协调

use super::super::resources::ResourceBindings;
use super::{
    allowlist::{Connector, Tool},
    files::{FileOwner, unavailable},
    invalid,
    policy::{CheckedCall, discovery_filter},
};
use crate::credential::{
    CodexSelectionModel, CodexSessionAffinity, MediaAccess, root_session_affinity,
    session_affinity_with_headers,
};
use crate::transport::client::{AppsMcp, JsonEndpoint};
use bytes::Bytes;
use gateway_core::{
    account::{GroupPermissions, ProviderAccount, ProviderAccountId},
    engine::middleware::MiddlewareHeader,
    error::ProviderError,
    operation::{ProviderHttpMethod, ProviderHttpRequest},
    policy::ClientApiKeyId,
    routing::PublicModelId,
};
use gateway_protocol::openai::{OPENAI_PROTOCOL, mcp};
use serde::Deserialize;
use serde_json::{Map, Value, value::RawValue};
use std::time::Duration;

// 只提取会影响账号权限和线程隔离的字段，上传参数由上游解释
#[derive(Deserialize)]
struct FileContext<'a> {
    codex_connector_id: Option<String>,
    codex_action_name: Option<String>,
    codex_model: Option<String>,
    #[serde(borrow)]
    codex_thread_id: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ToolParams<'a> {
    name: String,
    #[serde(borrow)]
    arguments: &'a RawValue,
    #[serde(borrow, default, rename = "_meta", deserialize_with = "raw_meta")]
    meta: Option<&'a RawValue>,
}

// 显式 null 也占用原字段的位置，不能再追加一个同名键
fn raw_meta<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(de).map(Some)
}

enum Action {
    Create {
        thread: Option<String>,
        connector: Connector,
    },
    Confirm(FileOwner),
    Discover(mcp::Discovery, GroupPermissions),
    Call(CheckedCall),
}

pub(in crate::provider) struct MediaRequest {
    action: Action,
    resources: ResourceBindings,
    pub(in crate::provider) model: Option<PublicModelId>,
    pub(in crate::provider) path: String,
    body: Bytes,
}

impl ResourceBindings {
    pub(in crate::provider) async fn prepare_media(
        &self,
        request: &ProviderHttpRequest,
        key: &ClientApiKeyId,
        permissions: GroupPermissions,
    ) -> Result<MediaRequest, ProviderError> {
        if request.method() != ProviderHttpMethod::Post
            || request.payload().protocol() != OPENAI_PROTOCOL
            || request.query().is_some()
        {
            return Err(invalid());
        }
        let body = request.payload().body();
        let (action, path, model) = match request.endpoint() {
            "video-files" => {
                let context: FileContext<'_> =
                    serde_json::from_slice(body).map_err(|_| invalid())?;
                let connector = Tool::upload(
                    context.codex_connector_id.as_deref(),
                    context.codex_action_name.as_deref(),
                )
                .ok_or_else(invalid)?;
                connector
                    .authorize(permissions)
                    .map_err(ProviderError::group_feature_denied)?;
                let model = context
                    .codex_model
                    .map(PublicModelId::new)
                    .transpose()
                    .map_err(|_| invalid())?;
                let thread = context
                    .codex_thread_id
                    .map(|raw| serde_json::from_str::<String>(raw.get()))
                    .transpose()
                    .map_err(|_| invalid())?
                    .filter(|thread| !thread.is_empty());
                (
                    Action::Create { thread, connector },
                    "/files".to_owned(),
                    model,
                )
            }
            "video-uploaded" => {
                let id = request
                    .payload()
                    .context()
                    .get("file_id")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                let owner = self.lookup_file(id, key).await?;
                owner
                    .record
                    .data
                    .connector
                    .authorize(permissions)
                    .map_err(ProviderError::group_feature_denied)?;
                let model = owner.record.data.model()?;
                (
                    Action::Confirm(owner),
                    format!("/files/{id}/uploaded"),
                    model,
                )
            }
            "video-mcp" => {
                let (action, model) = match mcp::client_request(body).ok_or_else(invalid)? {
                    mcp::ClientRequest::Discover(request) => {
                        (Action::Discover(request, permissions), None)
                    }
                    mcp::ClientRequest::Call { id, params } => {
                        let tool: ToolParams<'_> =
                            serde_json::from_str(params).map_err(|_| invalid())?;
                        let call = CheckedCall::prepare(
                            id,
                            &tool.name,
                            tool.arguments.get(),
                            self,
                            key,
                            permissions,
                        )
                        .await?;
                        let model = call.model()?;
                        (Action::Call(call), model)
                    }
                };
                (action, "/ps/mcp".to_owned(), model)
            }
            _ => return Err(invalid()),
        };
        Ok(MediaRequest {
            resources: self.clone(),
            action,
            model,
            path,
            body: body.clone(),
        })
    }
}

impl MediaRequest {
    fn scoped_tool_call(
        &self,
        allowed: Tool,
        key: &ClientApiKeyId,
        account: &ProviderAccountId,
    ) -> Result<Bytes, ProviderError> {
        let body = &self.body;
        let Some(mcp::ClientRequest::Call { params, .. }) = mcp::client_request(body) else {
            return Err(invalid());
        };
        let tool: ToolParams<'_> = serde_json::from_str(params).map_err(|_| invalid())?;
        // 保留客户端扩展，只由网关生成上游连接器路由与调用身份
        let mut meta = match tool.meta {
            Some(raw) => serde_json::from_str(raw.get()).map_err(|_| invalid())?,
            None => Map::new(),
        };
        crate::transport::scope_mcp_metadata(&mut meta, key, account);
        meta.insert("_codex_apps".into(), allowed.route());
        let meta = Value::Object(meta);
        let wire = if let Some(raw) = tool.meta {
            crate::transport::replace_body_fragment(body, raw.get(), &meta.to_string())
        } else {
            // params 已含工具名和参数，在结束括号前补入元数据
            let prefix = params.strip_suffix('}').ok_or_else(invalid)?;
            let end = &params[prefix.len()..];
            crate::transport::replace_body_fragment(body, end, &format!(r#","_meta":{meta}}}"#))
        };
        Ok(wire)
    }

    pub(in crate::provider) fn scoped_body(
        &self,
        key: &ClientApiKeyId,
        account: &ProviderAccountId,
    ) -> Result<Bytes, ProviderError> {
        if let Action::Call(call) = &self.action {
            return self.scoped_tool_call(call.tool, key, account);
        }
        let Action::Create {
            thread: Some(thread),
            ..
        } = &self.action
        else {
            return Ok(self.body.clone());
        };
        // 创建文件的账号在选号后才确定，与该账号的模型请求使用同一线程映射
        let context: FileContext<'_> = serde_json::from_slice(&self.body).map_err(|_| invalid())?;
        let raw = context.codex_thread_id.ok_or_else(invalid)?;
        Ok(crate::transport::scope_file_thread(
            &self.body, raw, thread, key, account,
        ))
    }

    pub(super) fn video_discovery(&self) -> Option<(Value, Self)> {
        let Action::Discover(mcp::Discovery::ListTools(id), permissions) = &self.action else {
            return None;
        };
        if !permissions.sound || !permissions.video_understanding {
            return None;
        }
        let video = Self {
            action: Action::Discover(
                mcp::Discovery::ListTools(id.clone()),
                GroupPermissions {
                    sound: false,
                    ..*permissions
                },
            ),
            resources: self.resources.clone(),
            model: None,
            path: self.path.clone(),
            body: self.body.clone(),
        };
        Some((id.clone(), video))
    }

    pub(in crate::provider) fn feature(&self) -> Option<gateway_core::account::GroupFeature> {
        let connector = match &self.action {
            Action::Create { connector, .. } => *connector,
            Action::Confirm(owner) => owner.record.data.connector,
            Action::Call(call) => call.tool.connector(),
            Action::Discover(_, permissions) => {
                match (permissions.sound, permissions.video_understanding) {
                    (true, false) => Connector::Sound,
                    (false, true) => Connector::Video,
                    _ => return None,
                }
            }
        };
        Some(connector.feature())
    }

    pub(in crate::provider) fn selection(&self) -> CodexSelectionModel<'_> {
        let model = self.model.as_ref().map(PublicModelId::as_str);
        let (owner, access) = match &self.action {
            Action::Discover(mcp::Discovery::ListTools(_), permissions) if permissions.sound => {
                return CodexSelectionModel::McpDiscovery;
            }
            Action::Discover(..) => (None, MediaAccess::OAuth),
            Action::Create { connector, .. } => (None, connector.access()),
            Action::Confirm(owner) => (Some(&owner.account), owner.record.data.connector.access()),
            Action::Call(call) => (call.owner(), call.tool.connector().access()),
        };
        CodexSelectionModel::Media(model, owner, access)
    }

    pub(in crate::provider) fn affinity(
        &self,
        request: &ProviderHttpRequest,
        headers: &[MiddlewareHeader],
        key: &ClientApiKeyId,
    ) -> Option<CodexSessionAffinity> {
        let Action::Create { thread, .. } = &self.action else {
            return None;
        };
        let mut body = Map::new();
        if let Some(id) = thread {
            body.insert("thread_id".into(), Value::String(id.clone()));
        }
        // 会话头和轮次元数据优先，缺失时用文件所属线程作为根会话
        session_affinity_with_headers(&body, request.payload().context(), headers, key)
            .or_else(|| root_session_affinity(thread.as_deref(), key))
    }

    pub(in crate::provider) async fn admit(
        &self,
        account: &ProviderAccount,
        ttl: Duration,
    ) -> Result<(), ProviderError> {
        if !self.selection().allows_account(account) {
            return Err(unavailable());
        }
        match &self.action {
            Action::Call(call) => call.admit(&self.resources, account, ttl).await,
            Action::Confirm(owner) if !self.resources.touch(owner, account, ttl).await? => {
                Err(unavailable())
            }
            _ => Ok(()),
        }
    }

    pub(in crate::provider) fn prohibits_replay(&self) -> bool {
        matches!(&self.action, Action::Call(call) if call.prohibits_replay())
    }

    pub(in crate::provider) fn endpoint(&self, account: &ProviderAccount) -> JsonEndpoint<'_> {
        match &self.action {
            Action::Discover(request, permissions) => JsonEndpoint::AppsMcp(
                &self.path,
                AppsMcp::Discover(request, discovery_filter(account, *permissions)),
            ),
            Action::Call(call) => JsonEndpoint::AppsMcp(
                &self.path,
                AppsMcp::Call {
                    id: &call.id,
                    preflight: call.preflight(),
                },
            ),
            Action::Create { .. } | Action::Confirm(_) => JsonEndpoint::MediaFile(&self.path),
        }
    }

    pub(in crate::provider) async fn observe(
        &mut self,
        account: &ProviderAccount,
        key: &ClientApiKeyId,
        ttl: Duration,
        body: &[u8],
    ) -> Result<(), ProviderError> {
        match &mut self.action {
            Action::Create { connector, .. } => {
                self.resources
                    .record_upload(account, key, ttl, body, self.model.as_ref(), *connector)
                    .await
            }
            Action::Confirm(owner) => self.resources.record_confirmation(owner, body).await,
            Action::Call(call) => call.observe(&self.resources, account, key, ttl, body).await,
            Action::Discover(..) => Ok(()),
        }
    }
}
