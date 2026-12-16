//! WS 组帧临时借用大字段，在回退、报错和取消时恢复原始请求

use serde_json::Value;

use crate::{
    automatic_context::locate_contexts, transport::protocol::responses::CodexResponsesRequest,
};

pub(super) struct WebSocketProjection<'a> {
    pub(super) original: &'a mut CodexResponsesRequest,
    pub(super) frame: CodexResponsesRequest,
    pub(super) prefix: Vec<Value>,
    pub(super) original_items: Option<Vec<(usize, Value)>>,
    moved: &'static [&'static str],
}

impl<'a> WebSocketProjection<'a> {
    pub(super) fn new(original: &'a mut CodexResponsesRequest, privacy: bool) -> Self {
        // 隐私策略可以重写任意路径，自动 Git 上下文还要按账号映射版本与标识
        let body = Value::Object(std::mem::take(original.body_mut()));
        let moved: &[_] = if privacy {
            &[]
        } else if locate_contexts(&body, true, || Ok(())).is_ok_and(|targets| targets.is_empty()) {
            &["input", "tools", "instructions"]
        } else {
            &["tools", "instructions"]
        };
        let mut frame = original.clone();
        if let Value::Object(body) = body {
            // 原位占位保持字段顺序，握手选路仍读取原始会话与续接信息
            *original.body_mut() = body
                .iter()
                .map(|(key, value)| {
                    let saved = if moved.contains(&key.as_str()) {
                        Value::Null
                    } else {
                        value.clone()
                    };
                    (key.clone(), saved)
                })
                .collect();
            *frame.body_mut() = body;
        }
        Self {
            original,
            frame,
            prefix: Vec::new(),
            original_items: moved.contains(&"input").then(Vec::new),
            moved,
        }
    }
}

impl Drop for WebSocketProjection<'_> {
    fn drop(&mut self) {
        for &key in self.moved {
            if let Some(value) = self.frame.body_mut().get_mut(key)
                && let Some(slot) = self.original.body_mut().get_mut(key)
            {
                if key == "input"
                    && let Value::Array(tail) = value
                {
                    // 改写时的下标属于发送部分，先恢复再拼回历史前缀
                    if let Some(items) = self.original_items.take() {
                        for (index, item) in items {
                            tail[index] = item;
                        }
                    }
                    if !self.prefix.is_empty() {
                        self.prefix.append(tail);
                        std::mem::swap(tail, &mut self.prefix);
                    }
                }
                *slot = value.take();
            }
        }
    }
}
