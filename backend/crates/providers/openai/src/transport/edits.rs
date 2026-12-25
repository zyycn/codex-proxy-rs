//! 记录传输、画像和账号隔离实际改动的字段，按相反顺序恢复原始正文

use serde_json::{Map, Value};

#[derive(Default)]
pub(super) struct BodyEdits(Vec<Edit>);

enum Edit {
    Replaced(String, Value),
    Inserted(&'static str, &'static str),
    Removed(&'static str, &'static str, usize, Value),
}

impl BodyEdits {
    pub(super) fn save_text(&mut self, path: String, original: String) {
        self.0.push(Edit::Replaced(path, Value::String(original)));
    }

    // 传输层只写入已知的协议键，用户自定义路径由隐私选择器单独跟踪
    pub(super) fn set(
        &mut self,
        parent: &'static str,
        fields: &mut Map<String, Value>,
        key: &'static str,
        value: Value,
    ) {
        if let Some(slot) = fields.get_mut(key) {
            self.0.push(Edit::Replaced(
                format!("{parent}/{key}"),
                std::mem::replace(slot, value),
            ));
        } else {
            fields.insert(key.into(), value);
            self.0.push(Edit::Inserted(parent, key));
        }
    }

    pub(super) fn remove(
        &mut self,
        parent: &'static str,
        fields: &mut Map<String, Value>,
        key: &'static str,
    ) {
        if fields.contains_key(key)
            && let Some(index) = fields.keys().position(|name| name == key)
            && let Some(value) = fields.shift_remove(key)
        {
            self.0.push(Edit::Removed(parent, key, index, value));
        }
    }

    pub(super) fn restore(&mut self, body: &mut Value) {
        for edit in self.0.drain(..).rev() {
            match edit {
                Edit::Replaced(path, original) => {
                    if let Some(value) = body.pointer_mut(&path) {
                        *value = original;
                    }
                }
                Edit::Inserted(parent, key) => {
                    if let Some(Value::Object(fields)) = body.pointer_mut(parent) {
                        fields.shift_remove(key);
                    }
                }
                Edit::Removed(parent, key, index, value) => {
                    if let Some(Value::Object(fields)) = body.pointer_mut(parent) {
                        fields.shift_insert(index, key.into(), value);
                    }
                }
            }
        }
    }
}
