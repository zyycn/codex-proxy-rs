//! 协议解码与请求聚合共同使用的能力事实，不依赖协议分派

/// Responses 显式选择的 Daybreak 档位，两个档位独立授权
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Daybreak {
    Blue,
    Red,
}

impl Daybreak {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blue => "daybreak_blue",
            Self::Red => "daybreak_red",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Blue, Self::Red]
            .into_iter()
            .find(|tier| tier.as_str() == value)
    }
}

/// 请求正文表达的能力要求
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestFacts {
    /// 显式输出预算
    pub max_output_tokens: Option<u64>,
    /// 工具声明
    pub tools: bool,
    /// 本轮必须执行托管搜索，区别于仅声明可用工具
    pub requires_web_search: bool,
    /// 图片输入
    pub vision: bool,
    /// 图片生成工具声明
    pub image_generation: bool,
    /// 推理配置
    pub reasoning: bool,
    /// JSON Schema 输出
    pub json_schema: bool,
    /// 原生服务端续接
    pub native_continuation: bool,
    /// 仅在客户端明确指定时限制账号
    pub daybreak: Option<Daybreak>,
}
