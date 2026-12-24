//! Sound 的工具参数、任务归属和回执处理

use std::time::Duration;

use gateway_core::{
    account::{ProviderAccount, ProviderAccountId},
    error::ProviderError,
    policy::ClientApiKeyId,
    upstream::UpstreamSendState,
};
use gateway_protocol::openai::mcp;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::resources::{Binding, FileReference, ResourceBindings, store_error};
use super::allowlist::{PUBLIC_VOICES, SoundRule};
use super::files::FileOwner;
use crate::transport::client::McpPreflight;

const TASK_DOMAIN: &str = "sound-task";

#[derive(Deserialize)]
struct Arguments {
    task_id: Option<String>,
    retry_task_id: Option<String>,
    source_state: Option<FileReference>,
    voice_id: Option<String>,
    source: Option<String>,
    after: Option<serde::de::IgnoredAny>,
    limit: Option<serde::de::IgnoredAny>,
}

pub(super) struct SoundCall {
    kind: SoundRule,
    task: Option<(String, Binding<()>)>,
    voice: Option<PublicVoice>,
}

fn invalid() -> ProviderError {
    ProviderError::invalid_request("Invalid Sound tool arguments.")
        .with_request_details("invalid_sound_request", None)
}

fn unavailable() -> ProviderError {
    ProviderError::invalid_request("The Sound task is unavailable for this client.")
        .with_request_details("sound_task_unavailable", None)
}

impl SoundCall {
    pub(super) async fn prepare(
        kind: SoundRule,
        args: &str,
        resources: &ResourceBindings,
        key: &ClientApiKeyId,
    ) -> Result<(Self, Option<FileOwner>), ProviderError> {
        let args: Arguments = serde_json::from_str(args).map_err(|_| invalid())?;
        if (args.task_id.is_some() && kind != SoundRule::Result)
            || (args.retry_task_id.is_some()
                && !matches!(kind, SoundRule::Generate | SoundRule::Extend))
            || (args.voice_id.is_some() && !matches!(kind, SoundRule::GetVoice | SoundRule::Extend))
            || (args.source_state.is_some() && kind != SoundRule::Extend)
            || (args.source.is_some() && kind != SoundRule::ListVoices)
        {
            return Err(invalid());
        }
        let task_id = match kind {
            SoundRule::Result => Some(args.task_id.ok_or_else(invalid)?),
            SoundRule::Generate => args.retry_task_id,
            SoundRule::Extend if args.source_state.is_some() != args.voice_id.is_some() => {
                args.retry_task_id
            }
            SoundRule::GetVoice if args.voice_id.is_some() => None,
            SoundRule::ListVoices
                if args.source.as_deref() == Some("voicecaster")
                    && args.after.is_none()
                    && args.limit.is_none() =>
            {
                None
            }
            _ => return Err(invalid()),
        };
        let task = if let Some(id) = task_id {
            let owner = resources
                .load(TASK_DOMAIN, &id)
                .await
                .map_err(|_| store_error(UpstreamSendState::NotSent))?
                .filter(|owner| owner.owned_by(key))
                .ok_or_else(unavailable)?;
            Some((id, owner))
        } else {
            None
        };
        let file = match args.source_state {
            Some(source) => Some(resources.confirmed_file(&source, key).await?),
            None => None,
        };
        if let (Some(file), Some((_, task))) = (&file, &task)
            && task.account != file.account
        {
            return Err(unavailable());
        }
        Ok((
            Self {
                kind,
                task,
                voice: args.voice_id.map(PublicVoice),
            },
            file,
        ))
    }

    pub(super) fn preflight(&self) -> Option<&dyn McpPreflight> {
        self.voice.as_ref().map(|voice| voice as &dyn McpPreflight)
    }

    pub(super) fn generates_audio(&self) -> bool {
        matches!(self.kind, SoundRule::Generate | SoundRule::Extend)
    }

    pub(super) fn owner(&self) -> Option<&ProviderAccountId> {
        self.task.as_ref().map(|(_, task)| &task.account)
    }

    pub(super) async fn admit(
        &self,
        resources: &ResourceBindings,
        account: &ProviderAccount,
        ttl: Duration,
    ) -> Result<(), ProviderError> {
        let Some((_, owner)) = &self.task else {
            return Ok(());
        };
        if !resources.touch(owner, account, ttl).await? {
            return Err(unavailable());
        }
        Ok(())
    }

    pub(super) async fn observe(
        &self,
        resources: &ResourceBindings,
        account: &ProviderAccount,
        key: &ClientApiKeyId,
        ttl: Duration,
        body: &[u8],
    ) -> Result<(), ProviderError> {
        if self.kind == SoundRule::ListVoices && public_voice_ids(body).is_none() {
            // 即使上游忽略了 source，也不能把私人目录交给下游
            return Err(super::protocol());
        }
        if !self.generates_audio() {
            return Ok(());
        }
        let Some(id) = task_id(body) else {
            return Ok(());
        };
        // 恢复请求可能返回原任务，已在准入时复核并续期
        if self
            .task
            .as_ref()
            .is_some_and(|(original, _)| *original == id)
        {
            return Ok(());
        }
        resources
            .create(TASK_DOMAIN, &id, account, key, (), ttl)
            .await
    }
}

// 已完成的任务可直接返回资源链接与任务标签，不从任意文本或签名地址中搜索 ID
fn task_id(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Receipt {
        task_id: String,
    }
    let output = mcp::tool_output(body)?;
    let id = match output.document::<Receipt>() {
        Some(receipt) => receipt.task_id,
        None => {
            let mut labels = output
                .linked_texts()?
                .filter_map(|text| text.strip_prefix("Task ID: "));
            let label = labels.next()?;
            if labels.next().is_some() {
                return None;
            }
            label.to_owned()
        }
    };
    let suffix = id
        .strip_prefix("ag_")
        .or_else(|| id.strip_prefix("audiogen_"))?;
    (suffix.len() == 32
        && suffix
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()))
    .then_some(id)
}

// 公共目录是音色归属的唯一来源，直接传 ID 也要在原租约内核对
struct PublicVoice(String);

impl McpPreflight for PublicVoice {
    fn request(&self, id: i64) -> Value {
        json!({
            "jsonrpc":"2.0", "id":id, "method":"tools/call",
            "params":{
                "name": PUBLIC_VOICES.name, "arguments":{"source":"voicecaster"},
                "_meta":{"_codex_apps":PUBLIC_VOICES.route()}
            }
        })
    }

    fn validate(&self, body: &[u8]) -> Result<(), ProviderError> {
        if public_voice_ids(body)
            .ok_or_else(super::protocol)?
            .any(|id| id == self.0)
        {
            return Ok(());
        }
        Err(
            ProviderError::invalid_request("Choose a voice from the public VoiceCaster library.")
                .with_request_details("sound_voice_unavailable", Some("voice_id"))
                .with_retry_prohibited(),
        )
    }
}

/// 目录请求与直接使用 ID 时的预检共用相同的公共来源校验
fn public_voice_ids(body: &[u8]) -> Option<impl Iterator<Item = String>> {
    #[derive(Deserialize)]
    struct Catalog {
        source: String,
        voices: Vec<Voice>,
    }
    #[derive(Deserialize)]
    struct Voice {
        voice_id: String,
    }
    let catalog = mcp::tool_output(body)?.document::<Catalog>()?;
    (catalog.source == "voicecaster")
        .then(|| catalog.voices.into_iter().map(|entry| entry.voice_id))
}

// 发现只声明网关实际允许的能力，调用时仍独立校验
pub(super) fn restrict_schema(
    rule: SoundRule,
    schema: &mut serde_json::Map<String, Value>,
) -> bool {
    if rule != SoundRule::ListVoices {
        return true;
    }
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return false;
    };
    let Some(source) = properties.get_mut("source").and_then(Value::as_object_mut) else {
        return false;
    };
    if source
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|options| !options.iter().any(|v| v == "voicecaster"))
    {
        return false;
    }
    source.insert("enum".into(), json!(["voicecaster"]));
    source.remove("default");
    properties.remove("after");
    properties.remove("limit");
    let Some(required) = schema
        .entry("required")
        .or_insert_with(|| json!([]))
        .as_array_mut()
    else {
        return false;
    };
    if !required.iter().any(|field| field == "source") {
        required.push(json!("source"));
    }
    true
}
