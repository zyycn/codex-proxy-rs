//! 分组功能开关与请求需要的授权

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GroupPermissions {
    pub image_generation: bool,
    pub subagents: bool,
    pub sound: bool,
    pub video_understanding: bool,
    pub live: bool,
    pub transcription: bool,
}

impl Default for GroupPermissions {
    fn default() -> Self {
        Self {
            image_generation: true,
            subagents: true,
            sound: true,
            video_understanding: true,
            live: true,
            transcription: true,
        }
    }
}

/// 请求使用的分组功能
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupFeature {
    ImageGeneration,
    CollaborativeSubagents,
    Sound,
    VideoUnderstanding,
    Live,
    Transcription,
}

impl GroupPermissions {
    #[must_use]
    pub const fn allows(self, feature: GroupFeature) -> bool {
        match feature {
            GroupFeature::ImageGeneration => self.image_generation,
            GroupFeature::CollaborativeSubagents => self.subagents,
            GroupFeature::Sound => self.sound,
            GroupFeature::VideoUnderstanding => self.video_understanding,
            GroupFeature::Live => self.live,
            GroupFeature::Transcription => self.transcription,
        }
    }

    pub(super) const fn restrict(&mut self, group: Self) {
        self.image_generation &= group.image_generation;
        self.subagents &= group.subagents;
        self.sound &= group.sound;
        self.video_understanding &= group.video_understanding;
        self.live &= group.live;
        self.transcription &= group.transcription;
    }

    /// 目录使用并集，所有组均允许的功能可跳过请求时的筛选
    pub(super) fn aggregate(groups: impl Iterator<Item = Self>) -> (Self, Self) {
        let mut any = Self {
            image_generation: false,
            subagents: false,
            sound: false,
            video_understanding: false,
            live: false,
            transcription: false,
        };
        let mut all = Self::default();
        for group in groups {
            any.image_generation |= group.image_generation;
            any.subagents |= group.subagents;
            any.sound |= group.sound;
            any.video_understanding |= group.video_understanding;
            any.live |= group.live;
            any.transcription |= group.transcription;
            all.restrict(group);
        }
        all.restrict(any);
        (any, all)
    }
}
