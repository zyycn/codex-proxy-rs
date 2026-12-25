//! 分组功能开关与 Key 绑定多个分组时的合并规则

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GroupPermissions {
    pub image_generation: bool,
    pub subagents: bool,
    pub sound: bool,
    pub video_understanding: bool,
    pub live: bool,
}

impl Default for GroupPermissions {
    fn default() -> Self {
        Self {
            image_generation: true,
            subagents: true,
            sound: true,
            video_understanding: true,
            live: true,
        }
    }
}

impl GroupPermissions {
    /// 任一绑定分组禁用的功能对整个 Key 禁用
    pub(crate) fn restrict(&mut self, group: Self) {
        self.image_generation &= group.image_generation;
        self.subagents &= group.subagents;
        self.sound &= group.sound;
        self.video_understanding &= group.video_understanding;
        self.live &= group.live;
    }
}
