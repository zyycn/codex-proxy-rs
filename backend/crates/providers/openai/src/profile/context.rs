//! 将自动 Git 上下文中的客户端版本与请求画像同步

use serde_json::Value;

use super::{CodexWireProfile, selection::ClientKind};

impl CodexWireProfile {
    pub(crate) fn apply_git_versions(&self, value: &mut Value) -> usize {
        // 官方 Desktop 26.1007.71326 的 codex_git_state 两个版本字段均可为空
        let mut changed = 0;
        for (field, version) in [
            ("appServerVersion", Some(self.codex_version.as_str())),
            (
                "appVersion",
                (self.client_kind == ClientKind::Desktop && !self.desktop_version.is_empty())
                    .then_some(self.desktop_version.as_str()),
            ),
        ] {
            let Some(current) = value.get_mut(field) else {
                continue;
            };
            if !(current.is_string() || current.is_null()) {
                continue;
            }
            let next = version.map_or(Value::Null, |version| Value::String(version.to_owned()));
            if *current != next {
                *current = next;
                changed += 1;
            }
        }
        changed
    }
}
