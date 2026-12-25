//! 隐私步骤只记录命中的路径和改写，提交时换出旧值，回滚时按相反顺序换回

use serde_json::Value;

/// 同一步的目标互不包含，选择时只读，所有目标验证通过后才改动正文
pub(super) enum Change {
    Replace(Value),
    Rename(Vec<String>),
    Members(Vec<(String, Change)>),
    Items(Vec<(usize, Change)>),
    Remove,
    Restore(usize, Value),
}

impl Change {
    pub(super) fn swap(&mut self, target: &mut Value) {
        match self {
            Self::Replace(value) => std::mem::swap(value, target),
            Self::Rename(keys) => {
                // 只交换键名，保留字段顺序，子树随原值移动
                if let Value::Object(object) = target {
                    let entries = std::mem::take(object);
                    for ((key, value), next) in entries.into_iter().zip(keys) {
                        object.insert(std::mem::replace(next, key), value);
                    }
                }
            }
            Self::Members(changes) => {
                if let Value::Object(object) = target {
                    for (key, change) in &mut *changes {
                        match change {
                            Self::Remove => {
                                if let Some(index) = object.keys().position(|name| name == key)
                                    && let Some(value) = object.shift_remove(key)
                                {
                                    *change = Self::Restore(index, value);
                                }
                            }
                            Self::Restore(index, value) => {
                                object.shift_insert(*index, std::mem::take(key), value.take());
                            }
                            _ => {
                                if let Some(value) = object.get_mut(key) {
                                    change.swap(value);
                                }
                            }
                        }
                    }
                    changes.reverse();
                }
            }
            Self::Items(changes) => {
                if let Value::Array(items) = target {
                    // 选择器从后向前删除，撤销时按原下标从前向后插回
                    for (index, change) in &mut *changes {
                        match change {
                            Self::Remove => *change = Self::Restore(*index, items.remove(*index)),
                            Self::Restore(_, value) => items.insert(*index, value.take()),
                            _ => change.swap(&mut items[*index]),
                        }
                    }
                    changes.reverse();
                }
            }
            // 删除和恢复均由父容器处理，选择器不允许删除作用范围根节点
            Self::Remove | Self::Restore(..) => {}
        }
    }
}

#[derive(Default)]
pub(super) struct BodyChanges(Vec<(String, Change)>);

impl BodyChanges {
    pub(super) fn push(&mut self, path: String, change: Change) {
        self.0.push((path, change));
    }

    pub(super) fn commit(self, body: &mut Value, undo: &mut Self) {
        for (path, mut change) in self.0 {
            if let Some(target) = body.pointer_mut(&path) {
                change.swap(target);
                undo.push(path, change);
            }
        }
    }

    pub(super) fn checkpoint(&self) -> usize {
        self.0.len()
    }

    pub(super) fn rollback(&mut self, body: &mut Value, checkpoint: usize) {
        for (path, mut change) in self.0.drain(checkpoint..).rev() {
            if let Some(target) = body.pointer_mut(&path) {
                change.swap(target);
            }
        }
    }
}
