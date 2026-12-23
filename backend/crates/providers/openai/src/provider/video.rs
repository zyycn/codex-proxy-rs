//! 直传视频的文件归属、可调用工具和上游参数边界

use gateway_core::{
    account::ProviderAccountId,
    operation::{ProviderHttpMethod, ProviderHttpRequest},
    policy::ClientApiKeyId,
    provider_ports::ResourceUpdate,
    routing::PublicModelId,
};
use gateway_protocol::openai::{VIDEO_METADATA_TOOL, VIDEO_VIEW_TOOL, mcp};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use super::resources::{Binding, store_error};
use super::*;
use crate::credential::{
    CodexSelectionModel, root_session_affinity, session_affinity_with_headers,
};
use crate::transport::client::{JsonEndpoint, VideoMcp};

const FILE_DOMAIN: &str = "video-file";
const CONNECTOR: &str = "connector_openai_video_tool";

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

#[derive(Deserialize)]
struct MetadataArgs {
    path: FileReference,
}

#[derive(Deserialize)]
struct FileReference {
    file_id: String,
    download_url: String,
}

#[derive(Deserialize)]
struct ViewArgs {
    source_ref: String,
}

#[derive(Serialize, Deserialize)]
struct FileState {
    model: Option<String>,
    download_hash: Option<[u8; 32]>,
}

impl FileState {
    fn model(&self) -> Result<Option<PublicModelId>, ProviderError> {
        self.model
            .clone()
            .map(PublicModelId::new)
            .transpose()
            .map_err(|_| store_error(UpstreamSendState::NotSent))
    }
}

type FileOwner = Binding<FileState>;

enum Action {
    Create { thread: Option<String> },
    Confirm(FileOwner),
    Discover(mcp::Discovery),
    Call { owner: FileOwner, id: Value },
}

pub(super) struct VideoRequest {
    action: Action,
    resources: ResourceBindings,
    pub(super) model: Option<PublicModelId>,
    pub(super) path: String,
    pub(super) body: Bytes,
}

fn invalid() -> ProviderError {
    ProviderError::invalid_request("Invalid video file or tool arguments.")
        .with_request_details("invalid_video_request", None)
}

fn unavailable() -> ProviderError {
    ProviderError::invalid_request("The video file is unavailable for this client.")
        .with_request_details("video_file_unavailable", Some("file_id"))
}

fn protocol() -> ProviderError {
    provider_error(ProviderErrorKind::Protocol, UpstreamSendState::Sent).with_retry_prohibited()
}

fn valid_id(id: &str) -> bool {
    // 上传确认会把 ID 拼入上游 URL，只接受单个路径段
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

impl ResourceBindings {
    async fn lookup_file(
        &self,
        id: &str,
        key: &ClientApiKeyId,
    ) -> Result<FileOwner, ProviderError> {
        if !valid_id(id) {
            return Err(unavailable());
        }
        self.load(FILE_DOMAIN, id)
            .await
            .map_err(|_| store_error(UpstreamSendState::NotSent))?
            .filter(|owner| owner.owned_by(key))
            .ok_or_else(unavailable)
    }

    pub(super) async fn prepare_video(
        &self,
        request: &ProviderHttpRequest,
        key: &ClientApiKeyId,
    ) -> Result<VideoRequest, ProviderError> {
        if request.method() != ProviderHttpMethod::Post
            || request.payload().protocol() != OPENAI_PROTOCOL
            || request.query().is_some()
        {
            return Err(invalid());
        }
        let body = request.payload().body();
        let (action, path, model, wire) = match request.endpoint() {
            "video-files" => {
                let context: FileContext<'_> =
                    serde_json::from_slice(body).map_err(|_| invalid())?;
                if context
                    .codex_connector_id
                    .as_deref()
                    .is_some_and(|id| id != CONNECTOR)
                    || context
                        .codex_action_name
                        .as_deref()
                        .is_some_and(|name| !matches!(name, "get_metadata" | "video_view"))
                {
                    return Err(invalid());
                }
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
                    Action::Create { thread },
                    "/files".to_owned(),
                    model,
                    body.clone(),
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
                let model = owner.record.data.model()?;
                (
                    Action::Confirm(owner),
                    format!("/files/{id}/uploaded"),
                    model,
                    body.clone(),
                )
            }
            "video-mcp" => {
                let (action, model, wire) = match mcp::client_request(body).ok_or_else(invalid)? {
                    mcp::ClientRequest::Discover(request) => {
                        (Action::Discover(request), None, body.clone())
                    }
                    mcp::ClientRequest::Call { id, params } => {
                        let (owner, wire) = self.tool_call(body, params, key).await?;
                        let model = owner.record.data.model()?;
                        (Action::Call { owner, id }, model, wire)
                    }
                };
                (action, "/ps/mcp".to_owned(), model, wire)
            }
            _ => return Err(invalid()),
        };
        Ok(VideoRequest {
            resources: self.clone(),
            action,
            model,
            path,
            body: wire,
        })
    }

    async fn tool_call(
        &self,
        body: &Bytes,
        params: &str,
        key: &ClientApiKeyId,
    ) -> Result<(FileOwner, Bytes), ProviderError> {
        let tool: ToolParams<'_> = serde_json::from_str(params).map_err(|_| invalid())?;
        let args = tool.arguments.get();
        let (name, id, expected_hash) = match tool.name.as_str() {
            VIDEO_METADATA_TOOL => {
                let MetadataArgs { path } = serde_json::from_str(args).map_err(|_| invalid())?;
                (
                    "get_metadata",
                    path.file_id,
                    Some(<[u8; 32]>::from(Sha256::digest(path.download_url))),
                )
            }
            VIDEO_VIEW_TOOL => {
                let ViewArgs { source_ref } = serde_json::from_str(args).map_err(|_| invalid())?;
                let id = source_ref.strip_prefix("sediment://").ok_or_else(invalid)?;
                ("video_view", id.to_owned(), None)
            }
            _ => return Err(invalid()),
        };
        let owner = self.lookup_file(&id, key).await?;
        let hash = owner.record.data.download_hash;
        if hash.is_none() || expected_hash.is_some_and(|h| Some(h) != hash) {
            return Err(unavailable());
        }
        // 保留客户端扩展，只由网关生成上游连接器路由与调用身份
        let mut meta = match tool.meta {
            Some(raw) => serde_json::from_str(raw.get()).map_err(|_| invalid())?,
            None => Map::new(),
        };
        crate::transport::scope_mcp_metadata(&mut meta, key, &owner.account);
        meta.insert(
            "_codex_apps".into(),
            json!({
                "resource_uri":format!("/{CONNECTOR}/implicit_link::{CONNECTOR}/{name}"),
                "contains_mcp_source":true,"call_id":format!("call_{}",Uuid::new_v4())
            }),
        );
        let meta = Value::Object(meta);
        let wire = if let Some(raw) = tool.meta {
            crate::transport::replace_body_fragment(body, raw.get(), &meta.to_string())
        } else {
            // params 已含工具名和参数，在结束括号前补入元数据
            let prefix = params.strip_suffix('}').ok_or_else(invalid)?;
            let end = &params[prefix.len()..];
            crate::transport::replace_body_fragment(body, end, &format!(r#","_meta":{meta}}}"#))
        };
        Ok((owner, wire))
    }
}

impl VideoRequest {
    pub(super) fn scoped_body(
        &self,
        key: &ClientApiKeyId,
        account: &ProviderAccountId,
    ) -> Result<Bytes, ProviderError> {
        let Action::Create {
            thread: Some(thread),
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

    pub(super) fn selection(&self) -> CodexSelectionModel<'_> {
        CodexSelectionModel::Video(
            self.model.as_ref().map(PublicModelId::as_str),
            match &self.action {
                Action::Create { .. } | Action::Discover(_) => None,
                Action::Confirm(owner) | Action::Call { owner, .. } => Some(&owner.account),
            },
        )
    }

    pub(super) fn affinity(
        &self,
        request: &ProviderHttpRequest,
        headers: &[MiddlewareHeader],
        key: &ClientApiKeyId,
    ) -> Option<CodexSessionAffinity> {
        let Action::Create { thread } = &self.action else {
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

    pub(super) async fn admit(
        &self,
        account: &ProviderAccount,
        ttl: Duration,
    ) -> Result<(), ProviderError> {
        if account.authentication_kind() != crate::credential::CODEX_AUTHENTICATION_KIND_OAUTH {
            return Err(unavailable());
        }
        let (Action::Confirm(owner) | Action::Call { owner, .. }) = &self.action else {
            return Ok(());
        };
        if !owner.matches(account) {
            return Err(unavailable());
        }
        let touch = ResourceUpdate::Touch {
            expected: &owner.raw,
            ttl,
        };
        if !self
            .resources
            .update(&owner.key, touch)
            .await
            .map_err(|_| store_error(UpstreamSendState::NotSent))?
        {
            return Err(unavailable());
        }
        Ok(())
    }

    pub(super) fn endpoint(&self) -> JsonEndpoint<'_> {
        match &self.action {
            Action::Discover(request) => {
                JsonEndpoint::VideoMcp(&self.path, VideoMcp::Discover(request))
            }
            Action::Call { id, .. } => JsonEndpoint::VideoMcp(&self.path, VideoMcp::Call(id)),
            Action::Create { .. } | Action::Confirm(_) => JsonEndpoint::VideoFile(&self.path),
        }
    }

    pub(super) async fn observe(
        &mut self,
        account: &ProviderAccount,
        key: &ClientApiKeyId,
        ttl: Duration,
        body: &[u8],
    ) -> Result<(), ProviderError> {
        match &mut self.action {
            Action::Create { .. } => {
                let value: Value = serde_json::from_slice(body).map_err(|_| protocol())?;
                let id = value["file_id"]
                    .as_str()
                    .filter(|id| valid_id(id))
                    .ok_or_else(protocol)?;
                if !value["upload_url"]
                    .as_str()
                    .is_some_and(|url| !url.is_empty())
                {
                    return Err(protocol());
                }
                self.resources
                    .create(
                        FILE_DOMAIN,
                        id,
                        account,
                        key,
                        FileState {
                            model: self.model.as_ref().map(|m| m.as_str().to_owned()),
                            download_hash: None,
                        },
                        ttl,
                    )
                    .await?;
            }
            Action::Confirm(owner) => {
                let value: Value = serde_json::from_slice(body).map_err(|_| protocol())?;
                if value["status"] == "success" {
                    let url = value["download_url"]
                        .as_str()
                        .filter(|url| !url.is_empty())
                        .ok_or_else(protocol)?;
                    owner.record.data.download_hash = Some(Sha256::digest(url).into());
                    let value = serde_json::to_vec(&owner.record).map_err(|_| protocol())?;
                    let update = ResourceUpdate::Replace {
                        expected: &owner.raw,
                        value: &value,
                    };
                    if !matches!(self.resources.update(&owner.key, update).await, Ok(true)) {
                        return Err(store_error(UpstreamSendState::Sent));
                    }
                }
            }
            Action::Call { .. } | Action::Discover(_) => {}
        }
        Ok(())
    }
}
