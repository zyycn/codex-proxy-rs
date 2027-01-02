//! 隐私策略配置、编译端口与无敏感值的执行结果，协议解析由 Provider 拥有

use std::{fmt, sync::Arc};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodexPrivacyPolicy {
    pub enabled: bool,
    pub on_error: PrivacyFailureMode,
    pub rules: Vec<PrivacyRule>,
}

impl fmt::Debug for CodexPrivacyPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexPrivacyPolicy")
            .field("enabled", &self.enabled)
            .field("on_error", &self.on_error)
            .field("rule_count", &self.rules.len())
            .finish()
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyFailureMode {
    #[default]
    SkipRule,
    RejectRequest,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyScope {
    TurnMetadata,
    DesktopGitContext,
    EnvironmentText,
    RequestBody,
    RequestHeader,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyAction {
    RegexReplace,
    SetValue,
    RenameKey,
    RemoveField,
    AnonymizeProject,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrivacyRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub steps: Vec<PrivacyStep>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrivacyStep {
    pub scope: PrivacyScope,
    pub selector: String,
    pub action: PrivacyAction,
    /// 删除动作的 null 表示无条件删除，字符串模式只匹配目标字符串值
    pub pattern: Option<String>,
    pub replacement: String,
    pub value: Value,
    pub replace_all: bool,
    pub case_insensitive: bool,
    pub multi_line: bool,
}

impl fmt::Debug for PrivacyRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivacyRule")
            .field("enabled", &self.enabled)
            .field("step_count", &self.steps.len())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for PrivacyStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivacyStep")
            .field("scope", &self.scope)
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

/// 编译和执行失败仅携带规则序号与静态原因，不回显表达式或请求内容
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize)]
#[serde(rename_all = "camelCase")]
#[error("privacy rule {rule_index}: {reason}")]
pub struct PrivacyError {
    pub rule_index: usize,
    pub reason: &'static str,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrivacyRuleOutcome {
    pub rule_id: String,
    pub matches: usize,
    pub status: String,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub reason: Option<String>,
}

/// 出站序列化结束后由调用方恢复临时借用的正文，闭包持有本次改写的原值
pub type PrivacyBodyRestore = Box<dyn FnOnce(&mut Value) + Send + Sync>;

/// Provider 定位的文本承载点，只在当前请求结构未变时有效
pub struct PrivacyTextTarget {
    pub scope: PrivacyScope,
    pub path: String,
    pub open: &'static str,
    pub close: &'static str,
    pub identified: bool,
}

/// 仅供本次出站使用，策略消费上游处理阶段已定位的目标并返回恢复操作
#[derive(Default)]
pub struct PrivacyProjection {
    pub targets: Option<Vec<PrivacyTextTarget>>,
    pub restore: Option<PrivacyBodyRestore>,
}

/// 已编译策略随快照冻结
pub trait CompiledPrivacyPolicy: fmt::Debug + Send + Sync {
    /// 非 JSON 请求仅提供实际存在的请求头和头内元数据
    fn apply_headers(
        &self,
        headers: &mut http::HeaderMap,
        session_scope: Option<&str>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<PrivacyRuleOutcome>, PrivacyError>;

    /// 临时借用请求正文时，即使后续规则拒绝请求，也必须能还原已提交的改写
    fn apply_projected(
        &self,
        body: &mut Value,
        headers: &mut http::HeaderMap,
        session_scope: Option<&str>,
        cancelled: &dyn Fn() -> bool,
        projection: &mut PrivacyProjection,
    ) -> Result<Vec<PrivacyRuleOutcome>, PrivacyError> {
        let original = body.clone();
        projection.restore = Some(Box::new(move |body| *body = original));
        self.apply(body, headers, &mut None, session_scope, cancelled)
    }

    /// 会话作用域由调用方冻结，不能从已改写的出站身份重新派生
    fn apply(
        &self,
        body: &mut Value,
        headers: &mut http::HeaderMap,
        turn_metadata: &mut Option<String>,
        session_scope: Option<&str>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<PrivacyRuleOutcome>, PrivacyError>;
}

pub trait PrivacyPolicyCompiler: fmt::Debug + Send + Sync {
    fn compile(
        &self,
        policy: &CodexPrivacyPolicy,
    ) -> Result<Arc<dyn CompiledPrivacyPolicy>, PrivacyError>;
}

/// 预览只接受管理员主动提供的受限样本，不读取实际请求记录
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrivacyPreviewRequest {
    pub policy: CodexPrivacyPolicy,
    pub body: Value,
    pub headers: std::collections::BTreeMap<String, Vec<String>>,
    pub turn_metadata: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrivacyPreviewResult {
    pub body: Value,
    pub headers: std::collections::BTreeMap<String, Vec<String>>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub turn_metadata: Option<String>,
    pub outcomes: Vec<PrivacyRuleOutcome>,
}
