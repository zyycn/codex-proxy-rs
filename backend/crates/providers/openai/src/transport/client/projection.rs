//! HTTP 与 WS 临时移出整份正文，发送、回退、报错和取消都按修改顺序的逆序恢复

use gateway_core::settings::privacy::{PrivacyError, PrivacyProjection, PrivacyScope};
use reqwest::header::HeaderMap;
use serde_json::Value;

use crate::{
    automatic_context::{is_complete, locate_contexts, rewrite_git_context},
    profile::CodexWireProfile,
    transport::{
        correlation::{self, CorrelationScope},
        edits::BodyEdits,
        protocol::responses::CodexResponsesRequest,
    },
};

use super::backend::{CodexBackendClient, CodexRequestContext, OpenAiUpstreamProtocol};

pub(super) struct BodyProjection<'a> {
    pub(super) original: &'a mut CodexResponsesRequest,
    pub(super) body: Value,
    pub(super) prefix: Option<Vec<Value>>,
    pub(super) input_edits: crate::compat::OutboundInputEdits,
    pub(super) edits: BodyEdits,
    pub(super) privacy: PrivacyProjection,
}

impl<'a> BodyProjection<'a> {
    pub(super) fn new(original: &'a mut CodexResponsesRequest) -> Self {
        let body = Value::Object(std::mem::take(original.body_mut()));
        Self {
            original,
            body,
            prefix: None,
            input_edits: Default::default(),
            edits: Default::default(),
            privacy: Default::default(),
        }
    }

    pub(super) fn apply_context(
        &mut self,
        client: &CodexBackendClient,
        profile: &CodexWireProfile,
        context: CodexRequestContext<'_>,
        headers: &mut HeaderMap,
    ) -> Result<(), PrivacyError> {
        let scope = CorrelationScope::for_request(
            context.client_api_key_id,
            context.provider_account_id,
            context.installation_id,
        );
        if !profile.passthrough
            && let Some(Value::String(originator)) =
                self.body.pointer_mut("/client_metadata/originator")
            && originator != &profile.originator
        {
            self.edits.save_text(
                "/client_metadata/originator".into(),
                std::mem::replace(originator, profile.originator.clone()),
            );
        }
        correlation::scope_request(
            &mut self.body,
            headers,
            scope,
            (client.protocol == OpenAiUpstreamProtocol::Codex)
                .then_some(self.original.guardian_role)
                .flatten(),
            &mut self.edits,
        );
        if !profile.passthrough || scope.is_some() {
            self.project_git(profile, scope, client)?;
        }
        Ok(())
    }

    fn project_git(
        &mut self,
        profile: &CodexWireProfile,
        scope: Option<CorrelationScope<'_>>,
        client: &CodexBackendClient,
    ) -> Result<(), PrivacyError> {
        let targets = locate_contexts(&self.body, || {
            if client
                .privacy
                .as_ref()
                .is_some_and(|(_, token, _)| token.is_cancelled())
            {
                return Err("请求已取消或超时");
            }
            Ok(())
        })
        .map_err(|reason| PrivacyError {
            rule_index: 0,
            reason,
        })?;
        for target in targets
            .iter()
            .filter(|t| t.scope == PrivacyScope::DesktopGitContext)
        {
            let Some(Value::String(text)) = self.body.pointer_mut(&target.path) else {
                continue;
            };
            if text.len() > 1024 * 1024 || !is_complete(target, text) {
                continue;
            }
            // 画像与隔离独立校验编码上限，某步无法写回时仍保留另一方的有效修改
            let mut next = None;
            if !profile.passthrough
                && let Ok(Some((updated, _))) = rewrite_git_context(text, 1024 * 1024, |value| {
                    Ok(profile.apply_git_versions(value))
                })
            {
                next = Some(updated);
            }
            if let Some(scope) = scope
                && let Ok(Some((updated, _))) =
                    rewrite_git_context(next.as_deref().unwrap_or(text), 1024 * 1024, |value| {
                        Ok(correlation::scope_git_fields(value, scope))
                    })
            {
                next = Some(updated);
            }
            if let Some(updated) = next {
                self.edits
                    .save_text(target.path.clone(), std::mem::replace(text, updated));
            }
        }
        if client.privacy.is_some() {
            self.privacy.targets = Some(targets);
        }
        Ok(())
    }
}

impl Drop for BodyProjection<'_> {
    fn drop(&mut self) {
        // 续接可以省略空前缀，此时同样要移除连接临时写入的上一轮 ID
        if self.prefix.is_some()
            && let Some(fields) = self.body.as_object_mut()
        {
            fields.shift_remove("previous_response_id");
        }
        if let Some(Value::Array(tail)) = self.body.get_mut("input") {
            std::mem::take(&mut self.input_edits).restore(tail);
            if let Some(mut prefix) = self.prefix.take() {
                prefix.append(tail);
                *tail = prefix;
            }
        }
        if let Some(restore) = self.privacy.restore.take() {
            restore(&mut self.body);
        }
        self.edits.restore(&mut self.body);
        if let Value::Object(fields) = self.body.take() {
            *self.original.body_mut() = fields;
        }
    }
}

pub(super) struct WebSocketProjection<'a> {
    pub(super) projection: BodyProjection<'a>,
    pub(super) frame: CodexResponsesRequest,
}

impl<'a> WebSocketProjection<'a> {
    pub(super) fn new(original: &'a mut CodexResponsesRequest) -> Self {
        // 先移出正文，只为 WS 握手复制传输上下文
        let mut projection = BodyProjection::new(original);
        let mut frame = projection.original.clone();
        if let Value::Object(body) = projection.body.take() {
            *frame.body_mut() = body;
        }
        Self { projection, frame }
    }
}

impl Drop for WebSocketProjection<'_> {
    fn drop(&mut self) {
        // 先从帧取回发送部分，再由 BodyProjection 恢复改写项和增量续接省略的前缀
        if self.projection.body.is_null() {
            self.projection.body = Value::Object(std::mem::take(self.frame.body_mut()));
        }
    }
}
