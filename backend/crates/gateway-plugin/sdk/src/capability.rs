//! 插件能力、调用阶段、挂载方式与贡献声明的线协议定义

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Deserializer, Serialize, de};

/// 宿主在发布前解析扩展项时使用的绑定方式，不改变插件的资源访问权限
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingKind {
    /// 随实例注册，不声明请求绑定
    Registration,
    /// 入口认证器与执行身份的显式映射
    Authentication,
    /// 按事件订阅旁路投递
    Observer,
    /// 按请求范围、阶段和顺序挂载
    Request,
}

// 能力名同时用于 JSON 键和默认贡献 ID，清单、注册和宿主均从此读取版本与阶段
macro_rules! capabilities {
    ($($variant:ident => ($id:literal, $version:literal, $binding:ident, [$($stage:ident),+]);)+) => {
        /// 能力描述插件提供的处理器，不承担宿主资源授权
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum Capability {
            $(#[serde(rename = $id)] $variant,)+
        }

        impl Capability {
            /// SDK 支持的全部扩展点
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// 稳定能力标识
            #[must_use]
            pub const fn identifier(self) -> &'static str {
                match self { $(Self::$variant => $id,)+ }
            }

            /// SDK 能描述的行为合同版本，具体宿主可以只开放其中一部分
            #[must_use]
            pub const fn contract_versions(self) -> &'static [u32] {
                match self { $(Self::$variant => &[$version],)+ }
            }

            /// 发布前需要解析的绑定类型
            #[must_use]
            pub const fn binding_kind(self) -> BindingKind {
                match self { $(Self::$variant => BindingKind::$binding,)+ }
            }

            /// 可出现在清单中的阶段，不包括附属的注册与公开管理方法
            #[must_use]
            pub const fn allowed_stages(self) -> &'static [Stage] {
                match self { $(Self::$variant => &[$(Stage::$stage),+],)+ }
            }
        }
    };
}

capabilities! {
    FrontendAuthentication => ("frontend_authentication", 2, Authentication, [Authentication]);
    Scheduler => ("scheduler", 6, Request, [Scheduling]);
    ModelRouter => ("model_router", 2, Request, [Routing]);
    ModelCatalog => ("model_catalog", 2, Registration, [Registration]);
    Provider => ("provider", 1, Registration, [Registration]);
    RetryPolicy => ("retry_policy", 2, Request, [Retry]);
    Middleware => ("middleware", 7, Request, [Http, WebSocket, Service, Request, Attempt, Outbound]);
    UpstreamAdapter => ("upstream_adapter", 5, Request, [Upstream]);
    Observer => ("observer", 2, Observer, [Observation]);
    CommandLine => ("command_line", 1, Registration, [CommandLine]);
    Management => ("management", 2, Registration, [Management]);
    Maintenance => ("maintenance", 1, Registration, [Maintenance]);
}

impl Capability {
    /// 固定调用阶段，只有中间件需要作者显式选择挂载边界
    #[must_use]
    pub const fn fixed_stages(self) -> &'static [Stage] {
        match self {
            Self::Middleware => &[],
            _ => self.allowed_stages(),
        }
    }

    /// 中间件可以任意排序选择多个不同的挂载阶段，其他能力必须完全匹配固定阶段
    #[must_use]
    pub fn accepts_stages(self, stages: &[Stage]) -> bool {
        let fixed = self.fixed_stages();
        if !fixed.is_empty() {
            return stages == fixed;
        }
        let allowed = self.allowed_stages();
        !stages.is_empty()
            && stages.len() <= allowed.len()
            && stages
                .iter()
                .enumerate()
                .all(|(index, stage)| allowed.contains(stage) && !stages[..index].contains(stage))
    }
}

/// 调用阶段描述当前处理器位置，具体资源约束由宿主按父调用核验
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Registration,
    Configuration,
    Authentication,
    Routing,
    Scheduling,
    Retry,
    Http,
    Service,
    #[serde(rename = "websocket")]
    WebSocket,
    Request,
    Attempt,
    /// Provider 发送前的完整请求准备，不执行上游发送
    Outbound,
    /// Core 登记已选账号的 attempt 后才启动的受管上游执行
    Upstream,
    Observation,
    Management,
    CommandLine,
    /// 未登录客户端触发的插件管理调用
    PublicManagement,
    /// 宿主针对已发布实例签发的幂等维护调用
    Maintenance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContributionDeclaration {
    #[serde(default)]
    pub id: String,
    #[serde(default = "default_capability_version")]
    pub version: u32,
    #[serde(default)]
    pub stages: Vec<Stage>,
    #[serde(default)]
    pub input_formats: Vec<String>,
    #[serde(default)]
    pub output_formats: Vec<String>,
    /// 在指定模型请求阶段省略二进制正文，next 默认沿用宿主原文
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub omit_body_at: BTreeSet<Stage>,
    /// HTTP 挂载的路径通配规则，省略时接收所有路径
    #[serde(
        default,
        skip_serializing_if = "BTreeSet::is_empty",
        deserialize_with = "deserialize_http_paths"
    )]
    pub http_paths: BTreeSet<String>,
    /// 仅投递原生 Responses 下行 error 事件中匹配的错误码
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub websocket_error_codes: BTreeSet<String>,
}

fn deserialize_http_paths<'de, D>(deserializer: D) -> Result<BTreeSet<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let paths = BTreeSet::deserialize(deserializer)?;
    // 显式声明的空列表不能意外扩大为全局挂载
    if paths.is_empty() {
        return Err(de::Error::custom("httpPaths 不能为空"));
    }
    Ok(paths)
}

const fn default_capability_version() -> u32 {
    1
}

/// 插件按能力标识索引的扩展项声明；每种能力至多声明一个处理器
pub type Contributions = BTreeMap<Capability, ContributionDeclaration>;

pub(crate) fn deserialize_contributions<'de, D>(deserializer: D) -> Result<Contributions, D::Error>
where
    D: Deserializer<'de>,
{
    struct ContributionsVisitor;

    impl<'de> de::Visitor<'de> for ContributionsVisitor {
        type Value = Contributions;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map with one declaration per plugin capability")
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: de::MapAccess<'de>,
        {
            let mut contributions = Contributions::new();
            while let Some((capability, declaration)) = map.next_entry()? {
                if contributions.insert(capability, declaration).is_some() {
                    return Err(de::Error::custom("duplicate plugin capability declaration"));
                }
            }
            Ok(contributions)
        }
    }

    deserializer.deserialize_map(ContributionsVisitor)
}
