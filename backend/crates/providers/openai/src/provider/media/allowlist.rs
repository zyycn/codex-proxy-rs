//! Codex Apps 白名单，发现、直调、内部预检和文件上传共用工具与连接器映射

use crate::credential::MediaAccess;
use gateway_core::{account::GroupPermissions, error::DeniedGroupFeature};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Connector {
    // 旧文件记录来自视频直传，没有 connector 字段
    #[default]
    Video,
    Sound,
}

impl Connector {
    pub(super) fn authorize(self, permissions: GroupPermissions) -> Result<(), DeniedGroupFeature> {
        let (allowed, feature) = match self {
            Self::Video => (
                permissions.video_understanding,
                DeniedGroupFeature::VideoUnderstanding,
            ),
            Self::Sound => (permissions.sound, DeniedGroupFeature::Sound),
        };
        allowed.then_some(()).ok_or(feature)
    }

    pub(super) const fn access(self) -> MediaAccess {
        match self {
            Self::Video => MediaAccess::OAuth,
            Self::Sound => MediaAccess::PaidOAuth,
        }
    }

    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::Video => "connector_openai_video_tool",
            Self::Sound => "connector_openai_audiogen",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SoundRule {
    Generate,
    Result,
    Extend,
    ListVoices,
    GetVoice,
}

#[derive(Clone, Copy)]
pub(super) enum Rule {
    VideoMetadata,
    VideoView,
    Sound(SoundRule),
}

#[derive(Clone, Copy)]
pub(super) struct Tool {
    pub name: &'static str,
    pub rule: Rule,
}

pub(super) const PUBLIC_VOICES: Tool =
    Tool::new("sound.list_voices", Rule::Sound(SoundRule::ListVoices));

// 没有通用透传规则，新增工具必须在此声明资源和权限校验方式
const ALLOWLIST: &[Tool] = &[
    Tool::new("video_understanding.get_metadata", Rule::VideoMetadata),
    Tool::new("video_understanding.video_view", Rule::VideoView),
    Tool::new("sound.generate_audio", Rule::Sound(SoundRule::Generate)),
    Tool::new("sound.get_audio_result", Rule::Sound(SoundRule::Result)),
    Tool::new("sound.extend_audio", Rule::Sound(SoundRule::Extend)),
    PUBLIC_VOICES,
    Tool::new("sound.get_voice", Rule::Sound(SoundRule::GetVoice)),
];

impl Tool {
    const fn new(name: &'static str, rule: Rule) -> Self {
        Self { name, rule }
    }

    pub(super) fn lookup(name: &str) -> Option<Self> {
        ALLOWLIST.iter().copied().find(|tool| tool.name == name)
    }

    pub(super) fn connector(self) -> Connector {
        match self.rule {
            Rule::VideoMetadata | Rule::VideoView => Connector::Video,
            Rule::Sound(_) => Connector::Sound,
        }
    }

    fn action(self) -> &'static str {
        self.name.split_once('.').expect("qualified tool name").1
    }

    pub(super) fn route(self) -> Value {
        let connector = self.connector().id();
        let action = self.action();
        json!({
            "resource_uri":format!("/{connector}/implicit_link::{connector}/{action}"),
            "contains_mcp_source":true,"call_id":format!("call_{}",Uuid::new_v4())
        })
    }

    // 未声明连接器的上传沿用既有视频入口，不能借用其他工具的上传权限
    pub(super) fn upload(connector: Option<&str>, action: Option<&str>) -> Option<Connector> {
        let connector = connector.unwrap_or(Connector::Video.id());
        ALLOWLIST
            .iter()
            .find(|tool| {
                tool.connector().id() == connector
                    && action.is_none_or(|name| tool.action() == name)
                    && matches!(
                        tool.rule,
                        Rule::VideoMetadata | Rule::VideoView | Rule::Sound(SoundRule::Extend)
                    )
            })
            .map(|tool| tool.connector())
    }
}
