//! HTTP 编码与 WS 组帧临时借用大字段，在回退、报错和取消时恢复原始请求

use gateway_core::settings::privacy::PrivacyBodyRestore;
use serde_json::Value;

use crate::{
    automatic_context::locate_contexts, transport::protocol::responses::CodexResponsesRequest,
};

pub(super) const LARGE_FIELDS: &[&str] = &["input", "tools", "instructions"];

pub(super) struct BodyProjection<'a> {
    pub(super) original: &'a mut CodexResponsesRequest,
    pub(super) body: Value,
    pub(super) prefix: Vec<Value>,
    pub(super) input_edits: crate::compat::OutboundInputEdits,
    pub(super) restore_privacy: Option<PrivacyBodyRestore>,
    git_contexts: Vec<(String, String)>,
}

impl<'a> BodyProjection<'a> {
    pub(super) fn new(original: &'a mut CodexResponsesRequest) -> Self {
        let body = Value::Object(std::mem::take(original.body_mut()));
        Self::project(original, body)
    }

    fn project(original: &'a mut CodexResponsesRequest, body: Value) -> Self {
        // 画像和账号映射先于隐私规则改写自动 Git 快照，只备份它们能改动的文本
        let git_contexts = locate_contexts(&body, true, || Ok(()))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|target| {
                let text = body.pointer(&target.path)?.as_str()?;
                (text.len() <= 1024 * 1024 && target.is_complete(text))
                    .then(|| (target.path, text.to_owned()))
            })
            .collect();
        if let Value::Object(fields) = &body {
            // 原位占位保持字段顺序，握手选路仍读取原始会话与续接信息
            *original.body_mut() = fields
                .iter()
                .map(|(key, value)| {
                    let saved = if LARGE_FIELDS.contains(&key.as_str()) {
                        Value::Null
                    } else {
                        value.clone()
                    };
                    (key.clone(), saved)
                })
                .collect();
        }
        Self {
            original,
            body,
            prefix: Vec::new(),
            input_edits: Default::default(),
            restore_privacy: None,
            git_contexts,
        }
    }
}

impl Drop for BodyProjection<'_> {
    fn drop(&mut self) {
        // 先还原发送部分和历史前缀，隐私规则记录的下标才重新对应完整输入
        if let Some(Value::Array(tail)) = self.body.get_mut("input") {
            std::mem::take(&mut self.input_edits).restore(tail);
            if !self.prefix.is_empty() {
                self.prefix.append(tail);
                std::mem::swap(tail, &mut self.prefix);
            }
        }
        if let Some(restore) = self.restore_privacy.take() {
            restore(&mut self.body);
        }
        for (path, text) in self.git_contexts.drain(..) {
            if let Some(target) = self.body.pointer_mut(&path) {
                *target = Value::String(text);
            }
        }
        for &key in LARGE_FIELDS {
            if let Some(value) = self.body.get_mut(key)
                && let Some(slot) = self.original.body_mut().get_mut(key)
            {
                *slot = value.take();
            }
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
        let body = Value::Object(std::mem::take(original.body_mut()));
        let mut frame = original.clone();
        let mut projection = BodyProjection::project(original, body);
        if let Value::Object(body) = projection.body.take() {
            *frame.body_mut() = body;
        }
        Self { projection, frame }
    }
}

impl Drop for WebSocketProjection<'_> {
    fn drop(&mut self) {
        // 先从帧取回发送部分，再由 BodyProjection 恢复改写项和增量续接省略的前缀
        self.projection.body = Value::Object(std::mem::take(self.frame.body_mut()));
    }
}
