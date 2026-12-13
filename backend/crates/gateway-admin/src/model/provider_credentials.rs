//! Provider 管理能力交换的中立 Command 与 Result

use std::{collections::BTreeSet, fmt, pin::Pin};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, NaiveDate, Utc};
use futures::Stream;
use gateway_core::{
    account::{OpaqueProviderData, ProviderAccountId, ProviderAccountIdentity},
    operation::RawJsonPayload,
    routing::{ProviderKind, UpstreamModelId},
};
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    AdminError, MutationActor, MutationContext, PageSize, Revision,
    accounts::{
        AccountImportSettings, AccountRecord, AccountSummary, AccountUsage, CredentialState,
    },
};

/// Provider-owned JSON；公共层只搬运且 Debug 不输出值
#[derive(Clone, PartialEq)]
pub struct ProviderDocument(OpaqueProviderData);

impl ProviderDocument {
    #[must_use]
    pub const fn new(data: OpaqueProviderData) -> Self {
        Self(data)
    }

    /// 仅具体 Provider 可以解释内部字段
    #[must_use]
    pub const fn expose_to_provider(&self) -> &OpaqueProviderData {
        &self.0
    }

    #[must_use]
    pub fn into_provider_data(self) -> OpaqueProviderData {
        self.0
    }
}

impl fmt::Debug for ProviderDocument {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProviderDocument([PROVIDER_OWNED])")
    }
}

/// Provider credential 详情
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialDetails {
    pub config_revision: Revision,
    pub credential: AccountRecord,
}

/// Provider 正式文档批量导入命令
pub struct ImportCredentials {
    pub outbound_proxy_id: Option<String>,
    pub settings: Option<AccountImportSettings>,
    pub context: MutationContext,
    pub document: ProviderDocument,
}

impl fmt::Debug for ImportCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImportCredentials")
            .field("context", &self.context)
            .field("document", &self.document)
            .finish()
    }
}

/// 批量导入提交结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialImportResult {
    /// 本次事务首次创建的账号，同身份重新导入沿用已有账号
    pub created_ids: std::collections::BTreeSet<ProviderAccountId>,
    pub config_revision: Revision,
    pub credential_ids: Vec<ProviderAccountId>,
}

/// Provider 解析导入文档时只接收不透明文档，不接触 revision 或审计上下文
pub struct PrepareCredentialImport {
    pub default_outbound_proxy: Option<gateway_core::account::OutboundProxy>,
    pub document: ProviderDocument,
}

impl fmt::Debug for PrepareCredentialImport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PrepareCredentialImport")
            .field("document", &self.document)
            .finish()
    }
}

/// Provider 已验证、可由 Store 原子创建的一份 credential
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedCredentialCreate {
    /// 同身份重复导入时，允许沿用与此标识匹配的本地目录
    pub preserve_catalog_etag: Option<String>,
    pub model_access: Option<gateway_core::account::AccountModelAccess>,
    pub outbound_proxy: Option<gateway_core::account::OutboundProxy>,
    pub account_id: ProviderAccountId,
    pub provider_kind: ProviderKind,
    pub name: String,
    pub email: Option<String>,
    pub upstream_user_id: Option<String>,
    pub upstream_account_id: Option<String>,
    pub plan_type: Option<String>,
    pub authentication_kind: String,
    pub provider_material: ProviderDocument,
    pub has_refresh_token: bool,
    pub access_token_expires_at: Option<DateTime<Utc>>,
    pub next_refresh_at: Option<DateTime<Utc>>,
    pub enabled: bool,
    pub credential_state: CredentialState,
    pub credential_observed_at: DateTime<Utc>,
}

/// Provider 对一份导入文档的完整验证结果
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedCredentialImport {
    pub provider_kind: ProviderKind,
    pub credentials: Vec<PreparedCredentialCreate>,
}

/// Admin 交给 Store 的导入事务命令
#[derive(Debug, Clone, PartialEq)]
pub struct CredentialImportCommit {
    pub outbound_proxy: Option<super::proxies::ImportProxyBinding>,
    pub settings: Option<AccountImportSettings>,
    pub prepared: PreparedCredentialImport,
}

/// OAuth pending owner 的中立身份；不编码具体 Provider 的 Redis key 或 JSON
#[derive(Clone, PartialEq, Eq)]
pub enum AuthorizationOwner {
    AdminSession { admin_user_id: String },
    AdminApiKey,
    System,
}

impl fmt::Debug for AuthorizationOwner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AuthorizationOwner([REDACTED])")
    }
}

/// Provider 写入 pending payload 与 Redis owner binding 所需的全部中立字段
#[derive(Clone, PartialEq, Eq)]
pub struct AuthorizationOwnerBinding {
    owner: AuthorizationOwner,
    started_request_id: String,
}

impl AuthorizationOwnerBinding {
    #[must_use]
    pub fn from_context(context: &MutationContext) -> Self {
        let owner = match &context.actor {
            MutationActor::AdminSession { admin_user_id } => AuthorizationOwner::AdminSession {
                admin_user_id: admin_user_id.clone(),
            },
            MutationActor::AdminApiKey => AuthorizationOwner::AdminApiKey,
            MutationActor::System => AuthorizationOwner::System,
        };
        Self {
            owner,
            started_request_id: context.request_id.clone(),
        }
    }

    #[must_use]
    pub const fn owner(&self) -> &AuthorizationOwner {
        &self.owner
    }

    #[must_use]
    pub fn started_request_id(&self) -> &str {
        &self.started_request_id
    }

    #[must_use]
    pub fn matches_context(&self, context: &MutationContext) -> bool {
        Self::from_context(context).owner == self.owner
    }
}

impl fmt::Debug for AuthorizationOwnerBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AuthorizationOwnerBinding([REDACTED])")
    }
}

/// OAuth 完成时应创建新账号还是 CAS 更新既有 credential
///
/// 重新授权只绑定稳定的账号身份：credential revision 由服务端在临近写入时读取，
/// 长流程期间的后台刷新不得让恢复操作失效
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizationMutationTarget {
    Create { name: String },
    Reauthorize { account_id: ProviderAccountId },
}

/// 必须完整进入 Provider opaque pending payload、并在 complete 后原样恢复的事务信封
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAuthorizationMutation {
    agent_name: Option<String>,
    authentication_kind: Option<String>,
    provider_kind: ProviderKind,
    target: AuthorizationMutationTarget,
    owner_binding: AuthorizationOwnerBinding,
    outbound_proxy: Option<gateway_core::account::OutboundProxy>,
    outbound_proxy_id: Option<String>,
}

impl PendingAuthorizationMutation {
    #[must_use]
    pub const fn new(
        provider_kind: ProviderKind,
        target: AuthorizationMutationTarget,
        owner_binding: AuthorizationOwnerBinding,
    ) -> Self {
        Self {
            provider_kind,
            authentication_kind: None,
            agent_name: None,
            target,
            owner_binding,
            outbound_proxy: None,
            outbound_proxy_id: None,
        }
    }

    #[must_use]
    pub const fn provider_kind(&self) -> &ProviderKind {
        &self.provider_kind
    }

    #[must_use]
    pub fn with_agent_name(mut self, name: Option<String>) -> Self {
        self.agent_name = name;
        self
    }

    #[must_use]
    pub fn agent_name(&self) -> Option<&str> {
        self.agent_name.as_deref()
    }

    #[must_use]
    pub fn with_authentication_kind(mut self, kind: Option<String>) -> Self {
        self.authentication_kind = kind;
        self
    }

    #[must_use]
    pub fn authentication_kind(&self) -> Option<&str> {
        self.authentication_kind.as_deref()
    }

    #[must_use]
    pub const fn target(&self) -> &AuthorizationMutationTarget {
        &self.target
    }

    #[must_use]
    pub const fn owner_binding(&self) -> &AuthorizationOwnerBinding {
        &self.owner_binding
    }

    #[must_use]
    pub fn with_outbound_proxy(
        mut self,
        proxy: Option<gateway_core::account::OutboundProxy>,
    ) -> Self {
        self.outbound_proxy = proxy;
        self
    }

    pub fn outbound_proxy(&self) -> Option<&gateway_core::account::OutboundProxy> {
        self.outbound_proxy.as_ref()
    }

    #[must_use]
    pub fn with_outbound_proxy_id(mut self, id: Option<String>) -> Self {
        self.outbound_proxy_id = id;
        self
    }

    pub fn outbound_proxy_id(&self) -> Option<&str> {
        self.outbound_proxy_id.as_deref()
    }
}

impl PendingAuthorizationMutation {
    /// 编码 v1 中立事务字段；版本号的位置和 Provider 私有外层文档由 adapter 保持
    #[must_use]
    pub fn to_storage_v1(&self) -> Map<String, Value> {
        let target = match &self.target {
            AuthorizationMutationTarget::Create { name } => {
                serde_json::json!({"kind": "create", "name": name})
            }
            AuthorizationMutationTarget::Reauthorize { account_id } => {
                serde_json::json!({"kind": "reauthorize", "account_id": account_id.to_string()})
            }
        };
        let owner = match self.owner_binding.owner() {
            AuthorizationOwner::AdminSession { admin_user_id } => {
                serde_json::json!({"kind": "admin_session", "admin_user_id": admin_user_id})
            }
            AuthorizationOwner::AdminApiKey => serde_json::json!({"kind": "admin_api_key"}),
            AuthorizationOwner::System => serde_json::json!({"kind": "system"}),
        };
        let mut document = Map::from_iter([
            (
                "provider_kind".to_owned(),
                Value::String(self.provider_kind.as_str().to_owned()),
            ),
            ("target".to_owned(), target),
            ("owner".to_owned(), owner),
            (
                "started_request_id".to_owned(),
                Value::String(self.owner_binding.started_request_id().to_owned()),
            ),
        ]);
        if let Some(name) = &self.agent_name {
            document.insert("agent_name".to_owned(), Value::String(name.clone()));
        }
        if let Some(kind) = &self.authentication_kind {
            document.insert(
                "authentication_kind".to_owned(),
                Value::String(kind.clone()),
            );
        }
        if let Some(proxy) = &self.outbound_proxy {
            document.insert(
                "outbound_proxy_url".to_owned(),
                Value::String(proxy.expose_url().to_owned()),
            );
            if proxy.max_websocket_connections() != 0 {
                document.insert(
                    "outbound_proxy_max_websocket_connections".to_owned(),
                    Value::from(proxy.max_websocket_connections()),
                );
            }
        }
        if let Some(id) = &self.outbound_proxy_id {
            document.insert("outbound_proxy_id".to_owned(), Value::String(id.clone()));
        }
        document
    }

    /// 恢复 adapter 已确认版本为 v1 的中立事务字段
    ///
    /// # Errors
    ///
    /// 文档字段、Provider kind 或账号身份非法时返回错误，不携带原始 pending 内容
    pub fn from_storage_v1(value: Value) -> Result<Self, AdminError> {
        let invalid = || AdminError::invalid("invalid pending authorization mutation");
        let document: StoredAuthorizationMutationV1 =
            serde_json::from_value(value).map_err(|_| invalid())?;
        let provider_kind = ProviderKind::new(document.provider_kind).map_err(|_| invalid())?;
        let target = match document.target {
            StoredAuthorizationTargetV1::Create { name } => {
                AuthorizationMutationTarget::Create { name }
            }
            StoredAuthorizationTargetV1::Reauthorize { account_id } => {
                AuthorizationMutationTarget::Reauthorize {
                    account_id: ProviderAccountId::new(account_id).map_err(|_| invalid())?,
                }
            }
        };
        let owner = match document.owner {
            StoredAuthorizationOwnerV1::AdminSession { admin_user_id } => {
                AuthorizationOwner::AdminSession { admin_user_id }
            }
            StoredAuthorizationOwnerV1::AdminApiKey => AuthorizationOwner::AdminApiKey,
            StoredAuthorizationOwnerV1::System => AuthorizationOwner::System,
        };
        let proxy = document
            .outbound_proxy_url
            .as_deref()
            .map(gateway_core::account::OutboundProxy::parse)
            .transpose()
            .map_err(|_| invalid())?;
        let proxy = match (proxy, document.outbound_proxy_max_websocket_connections) {
            (Some(proxy), Some(limit)) => Some(proxy.with_max_websocket_connections(limit)),
            (None, Some(_)) => return Err(invalid()),
            (proxy, None) => proxy,
        };
        Ok(Self::new(
            provider_kind,
            target,
            AuthorizationOwnerBinding {
                owner,
                started_request_id: document.started_request_id,
            },
        )
        .with_outbound_proxy(proxy)
        .with_authentication_kind(document.authentication_kind)
        .with_agent_name(document.agent_name)
        .with_outbound_proxy_id(document.outbound_proxy_id))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAuthorizationMutationV1 {
    agent_name: Option<String>,
    authentication_kind: Option<String>,
    provider_kind: String,
    target: StoredAuthorizationTargetV1,
    owner: StoredAuthorizationOwnerV1,
    started_request_id: String,
    #[serde(default)]
    outbound_proxy_url: Option<String>,
    #[serde(default)]
    outbound_proxy_max_websocket_connections: Option<u32>,
    #[serde(default)]
    outbound_proxy_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StoredAuthorizationTargetV1 {
    Create { name: String },
    Reauthorize { account_id: String },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StoredAuthorizationOwnerV1 {
    AdminSession { admin_user_id: String },
    AdminApiKey,
    System,
}

/// Provider 授权请求
#[derive(Debug, Clone, PartialEq)]
pub struct StartAuthorization {
    pub agent_name: Option<String>,
    pub authentication_kind: Option<String>,
    pub context: MutationContext,
    pub name: String,
    pub reauthorization: Option<ProviderAccountId>,
    pub outbound_proxy: Option<super::proxies::AccountProxySelection>,
}

/// OAuth 流程启动结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationStarted {
    pub flow_id: String,
    pub authorization_url: String,
    pub expires_at: DateTime<Utc>,
}

/// refresh/rotate/reauthorize 的 lease 或 completion 生命周期
///
/// 该 guard 不可 Clone
/// Admin 只能在 Store CAS 与审计事务成功后调用 `finish`；失败路径直接
/// drop，使 Provider 可以释放 lease 或执行补偿
pub trait CredentialCommitGuard: Send + 'static {
    fn finish(self: Box<Self>);
}

/// OAuth pending claim 在 Store 事务结果确定后执行的显式结算动作
///
/// OAuth provider 必须在 credential 准备阶段持有 claim：Store 提交成功后消费 flow，提交或
/// 校验失败后释放 flow
/// 异步结算不能依赖 `Drop`，否则请求提前返回会让同一授权流无谓地
/// 进入短暂的不可重试状态
#[async_trait]
pub trait AuthorizationCommitGuard: Send + 'static {
    /// Store 已提交 OAuth credential 后消费对应的一次性 flow
    async fn commit(self: Box<Self>) -> Result<(), AdminError>;

    /// Store 未提交 OAuth credential 时释放 claim，允许同一 flow 重试
    async fn abort(self: Box<Self>) -> Result<(), AdminError>;
}

/// OAuth complete 后由 Provider 返回的准备结果；Store 仍是唯一提交者
pub enum PreparedAuthorizationCredential {
    Create(Box<PreparedCredentialCreate>),
    Reauthorize(Box<PreparedCredentialRotation>),
}

/// Provider 从 opaque pending payload 恢复的信封与已验证 credential 必须一起返回
pub struct PreparedAuthorizationCommit {
    pub pending: PendingAuthorizationMutation,
    pub credential: PreparedAuthorizationCredential,
    authorization_guard: Option<Box<dyn AuthorizationCommitGuard>>,
}

impl fmt::Debug for PreparedAuthorizationCommit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedAuthorizationCommit")
            .field("pending", &self.pending)
            .field("credential", &"[PREPARED]")
            .finish()
    }
}

/// Store 可持久化的 OAuth credential facts，不携带 Provider guard
#[derive(Debug, Clone, PartialEq)]
pub enum AuthorizationCredentialCommit {
    Create(Box<PreparedCredentialCreate>),
    Reauthorize(Box<PreparedCredentialRotationFacts>),
}

/// Admin 交给 Store 的 OAuth 原子事务命令
#[derive(Debug, Clone, PartialEq)]
pub struct AuthorizationCommit {
    pub key: AuthorizationReceiptKey,
    pub settings: Option<AccountImportSettings>,
    pub pending: PendingAuthorizationMutation,
    pub credential: AuthorizationCredentialCommit,
}

/// 回执以 Provider、授权流和管理员身份绑定；不持久化原始 flow 或回调材料
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AuthorizationReceiptKey {
    provider_kind: ProviderKind,
    flow_digest: String,
    owner_digest: String,
}

impl AuthorizationReceiptKey {
    pub fn new(
        provider_kind: ProviderKind,
        flow: &str,
        context: &MutationContext,
    ) -> Result<Self, AdminError> {
        use sha2::{Digest as _, Sha256};
        if flow.trim().is_empty() || flow.len() > 1024 || flow.chars().any(char::is_control) {
            return Err(AdminError::invalid("授权流程标识无效"));
        }
        Ok(Self {
            provider_kind,
            flow_digest: hex::encode(Sha256::digest(flow.as_bytes())),
            owner_digest: authorization_owner_digest(context),
        })
    }

    #[must_use]
    pub const fn provider_kind(&self) -> &ProviderKind {
        &self.provider_kind
    }

    #[must_use]
    pub fn flow_digest(&self) -> &str {
        &self.flow_digest
    }

    #[must_use]
    pub fn owner_digest(&self) -> &str {
        &self.owner_digest
    }

    #[must_use]
    pub fn matches_context(&self, context: &MutationContext) -> bool {
        authorization_owner_digest(context) == self.owner_digest
    }
}

fn authorization_owner_digest(context: &MutationContext) -> String {
    use sha2::{Digest as _, Sha256};
    let owner = match &context.actor {
        MutationActor::AdminSession { admin_user_id } => format!("admin_session:{admin_user_id}"),
        MutationActor::AdminApiKey => "admin_api_key".into(),
        MutationActor::System => "system".into(),
    };
    hex::encode(Sha256::digest(owner.as_bytes()))
}

impl fmt::Debug for AuthorizationReceiptKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AuthorizationReceiptKey([REDACTED])")
    }
}

/// 凭据事务对账号的实际影响，同身份授权可以更新既有账号
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialChange {
    Created,
    Updated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationCommitResult {
    pub result: CredentialMutationResult,
    /// 重放已提交回执时没有新的账号变更
    pub change: Option<CredentialChange>,
}

/// OAuth 准备结果拆解后的 Store 命令与两个结算 guard
///
/// Store 成功时先结束 credential guard，再消费 OAuth claim；失败时丢弃 credential guard 并
/// 释放 OAuth claim，使同一授权流可以重试
pub(crate) struct AuthorizationCommitSettlement {
    pub(crate) command: AuthorizationCommit,
    pub(crate) credential_guard: Option<Box<dyn CredentialCommitGuard>>,
    pub(crate) authorization_guard: Option<Box<dyn AuthorizationCommitGuard>>,
}

impl PreparedAuthorizationCommit {
    #[must_use]
    pub fn new(
        pending: PendingAuthorizationMutation,
        credential: PreparedAuthorizationCredential,
    ) -> Self {
        Self {
            pending,
            credential,
            authorization_guard: None,
        }
    }

    /// 让 OAuth claim 覆盖准备完成到 Store 事务结算之间的全部窗口
    #[must_use]
    pub fn with_authorization_guard(mut self, guard: Box<dyn AuthorizationCommitGuard>) -> Self {
        self.authorization_guard = Some(guard);
        self
    }

    pub(crate) fn into_commit(
        self,
        settings: Option<AccountImportSettings>,
        key: AuthorizationReceiptKey,
    ) -> AuthorizationCommitSettlement {
        let (credential, guard) = match self.credential {
            PreparedAuthorizationCredential::Create(credential) => {
                (AuthorizationCredentialCommit::Create(credential), None)
            }
            PreparedAuthorizationCredential::Reauthorize(prepared) => {
                let (facts, guard) = prepared.into_parts();
                (
                    AuthorizationCredentialCommit::Reauthorize(Box::new(facts)),
                    Some(guard),
                )
            }
        };
        AuthorizationCommitSettlement {
            command: AuthorizationCommit {
                key,
                settings,
                pending: self.pending,
                credential,
            },
            credential_guard: guard,
            authorization_guard: self.authorization_guard,
        }
    }

    pub(crate) async fn abort(self) -> Result<(), AdminError> {
        drop(self.credential);
        if let Some(guard) = self.authorization_guard {
            guard.abort().await?;
        }
        Ok(())
    }
}

/// 完成 Provider OAuth 流程
#[derive(Clone, PartialEq, Eq)]
pub struct CompleteAuthorization {
    pub settings: Option<AccountImportSettings>,
    pub context: MutationContext,
    pub flow_id: String,
    pub callback_url: String,
}

impl fmt::Debug for CompleteAuthorization {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CompleteAuthorization")
            .field("context", &self.context)
            .field("flow_id", &"[REDACTED]")
            .field("callback_url", &"[REDACTED]")
            .finish()
    }
}

/// Credential 生命周期写操作
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialMutation {
    pub context: MutationContext,
    pub account_id: ProviderAccountId,
}

/// Credential 写入提交结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialMutationResult {
    pub config_revision: Revision,
    pub account_id: ProviderAccountId,
    pub credential_revision: Option<Revision>,
}

/// 同一 Provider 管理范围内的 credential 批量删除
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialDeletion {
    pub context: MutationContext,
    pub account_ids: Vec<ProviderAccountId>,
}

/// Credential 批量删除提交结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialDeletionResult {
    pub config_revision: Revision,
    pub account_ids: Vec<ProviderAccountId>,
}

/// Provider-owned token 轮换命令
pub struct RotateCredential {
    pub mutation: CredentialMutation,
    pub provider_material: ProviderDocument,
    pub settings: Option<super::accounts::UpdateAccount>,
}

/// Provider 校验手工轮换材料时所需的非事务输入
pub struct PrepareCredentialRotation {
    pub account: AccountRecord,
    pub provider_material: ProviderDocument,
}

impl fmt::Debug for PrepareCredentialRotation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PrepareCredentialRotation")
            .field("account", &self.account)
            .field("provider_material", &self.provider_material)
            .finish()
    }
}

/// Provider 已验证、可由 Store 以 credential revision CAS 原子提交的轮换 facts
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedCredentialRotationFacts {
    pub account_id: ProviderAccountId,
    pub provider_kind: ProviderKind,
    pub expected_credential_revision: Revision,
    pub replacement_identity: Option<ProviderAccountIdentity>,
    pub name: String,
    pub email: Option<String>,
    pub plan_type: Option<String>,
    /// Token 刷新保留提交时的资料，不以准备阶段的副本覆盖新套餐
    pub preserve_profile: bool,
    /// 已核实同一身份续期时，允许把匹配此标识的目录续接至新凭据版本
    pub preserve_catalog_etag: Option<String>,
    /// 凭据或连接配置更新保留提交时的健康状态与错误事实
    pub preserve_credential_state: bool,
    pub preserve_access_token_expiry: bool,
    pub provider_material: ProviderDocument,
    pub has_refresh_token: bool,
    pub access_token_expires_at: Option<DateTime<Utc>>,
    pub next_refresh_at: Option<DateTime<Utc>>,
}

/// Provider 返回的轮换准备结果；guard 必须覆盖后续 Store CAS 与审计事务
pub struct PreparedCredentialRotation {
    facts: PreparedCredentialRotationFacts,
    guard: Box<dyn CredentialCommitGuard>,
}

impl PreparedCredentialRotation {
    #[must_use]
    pub fn new(
        facts: PreparedCredentialRotationFacts,
        guard: Box<dyn CredentialCommitGuard>,
    ) -> Self {
        Self { facts, guard }
    }

    /// 更新本身不能证明账号已恢复时，保留提交时的状态
    #[must_use]
    pub fn preserving_credential_state(mut self) -> Self {
        self.facts.preserve_credential_state = true;
        self
    }

    #[must_use]
    pub const fn facts(&self) -> &PreparedCredentialRotationFacts {
        &self.facts
    }

    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        PreparedCredentialRotationFacts,
        Box<dyn CredentialCommitGuard>,
    ) {
        (self.facts, self.guard)
    }
}

impl fmt::Debug for PreparedCredentialRotation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedCredentialRotation")
            .field("facts", &self.facts)
            .field("guard", &"[COMPLETION-GUARD]")
            .finish()
    }
}

/// Admin 交给 Store 的轮换或 refresh 事务命令
#[derive(Debug, Clone, PartialEq)]
pub struct CredentialRotationCommit {
    pub prepared: PreparedCredentialRotationFacts,
    pub settings: Option<super::accounts::UpdateAccount>,
}

impl fmt::Debug for RotateCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RotateCredential")
            .field("mutation", &self.mutation)
            .field("provider_material", &self.provider_material)
            .field("settings", &self.settings)
            .finish()
    }
}

/// 通用账号用量能否可靠归属到一个 Provider quota 窗口
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaLocalUsageAttribution {
    /// 窗口覆盖账号的全部请求，可按账号与时间范围聚合
    AccountWide,
    /// Provider 已确认该窗口覆盖的上游模型 ID
    Models(BTreeSet<String>),
    /// 缺少可用于归属本地用量的事实
    Unavailable,
}

/// Provider quota bucket 中窗口的官方位置语义
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderQuotaWindowRole {
    Primary,
    Secondary,
    Monthly,
}

impl ProviderQuotaWindowRole {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
            Self::Monthly => "monthly",
        }
    }
}

/// 一个 Provider quota 窗口的公共投影
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderQuotaWindow {
    pub upstream: Option<super::upstream_info::UpstreamQuotaWindow>,
    pub key: String,
    pub group: String,
    pub label: String,
    pub limit_id: Option<String>,
    pub limit_name: Option<String>,
    pub role: Option<ProviderQuotaWindowRole>,
    pub local_usage_attribution: QuotaLocalUsageAttribution,
    pub window_seconds: Option<u64>,
    pub used_percent: Option<f64>,
    pub reset_at: Option<DateTime<Utc>>,
    pub limit_reached: bool,
    pub local_usage: Option<AccountUsage>,
    pub provider_data: Option<ProviderDocument>,
}

impl ProviderQuotaWindow {
    pub(crate) fn observed_bounds(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let ends_at = self.reset_at?;
        let duration = chrono::Duration::try_seconds(i64::try_from(self.window_seconds?).ok()?)?;
        Some((ends_at.checked_sub_signed(duration)?, ends_at))
    }
}

/// 账号用量统计周期，区分上游额度周期与独立的本地统计范围
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AccountUsagePeriod {
    Weekly,
    Monthly,
    Daily,
    RecentWeek,
    General,
    Quota,
}

/// 缺少可归属整号的额度窗口时，Provider 选择的本地用量范围
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AccountUsageLookback {
    #[default]
    RollingDay,
    RecentWeek,
}

impl AccountUsageLookback {
    pub(crate) fn range(
        self,
        now: DateTime<Utc>,
        timezone: gateway_core::time::DeploymentTimeZone,
    ) -> Result<super::observability::TimeRange, super::AdminModelError> {
        use super::observability::{CalendarPeriod, TimeRange};

        match self {
            Self::RollingDay => Ok(TimeRange {
                start: now - chrono::Duration::hours(24),
                end: now,
            }),
            Self::RecentWeek => TimeRange::calendar_at(CalendarPeriod::SevenDays, now, timezone),
        }
    }

    pub(crate) fn period(self) -> AccountUsagePeriod {
        match self {
            Self::RollingDay => AccountUsagePeriod::Daily,
            Self::RecentWeek => AccountUsagePeriod::RecentWeek,
        }
    }
}

/// Provider 解释 quota 所需的公共请求事实
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderQuotaRequest {
    pub account_id: ProviderAccountId,
    pub refresh: bool,
    pub rolling_usage: Option<AccountUsage>,
}

/// 当前目录页已读取的账号事实；批量投影不触发上游刷新
#[derive(Debug, Clone, Copy)]
pub struct ProviderQuotaReadRequest<'a> {
    pub account: &'a AccountRecord,
    pub rolling_usage: Option<&'a AccountUsage>,
}

/// Provider 已解析的 quota 结果及其不透明差异字段
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ProviderQuota {
    /// 与选号共用当天的周额度消耗
    pub shift_usage: Option<gateway_core::account::duty::ShiftUsage>,
    pub paused_windows: Vec<String>,
    pub upstream: Option<super::upstream_info::ProviderUpstreamInfo>,
    /// 上游额度响应明确提供的套餐，可用于补全账号展示
    pub plan_type: Option<String>,
    /// 与同一观测中的套餐配套的展示文本
    pub plan_type_display: Option<String>,
    pub observed_at: Option<DateTime<Utc>>,
    pub refresh_token_expires_at: Option<DateTime<Utc>>,
    pub windows: Vec<ProviderQuotaWindow>,
    pub credits: Option<ProviderQuotaCredits>,
    /// 展示用快照级触顶事实（顶层或任一窗口触顶）；不参与账号状态派生
    pub limit_reached: bool,
    pub provider_data: Option<ProviderDocument>,
}

/// 上游点数余额的展示事实，保留原始十进制文本以避免精度损失
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderQuotaCredits {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
}

/// 空值和 `unknown` 代表未提供套餐；新的套餐标识仍按明确值保留
pub(crate) fn explicit_plan_type(value: Option<&str>) -> Option<&str> {
    value.filter(|value| {
        let value = value.trim();
        !value.is_empty() && !value.eq_ignore_ascii_case("unknown")
    })
}

/// 按需查询的订阅周期，不参与额度或账号可用性判断
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSubscription {
    pub starts_at: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
    pub will_renew: Option<bool>,
    pub billing_period: Option<String>,
    pub billing_currency: Option<String>,
    pub observed_at: DateTime<Utc>,
}

/// 按需汇聚的个人信息；资料查询失败不丢弃可用的订阅结果
#[derive(Debug, Clone)]
pub struct AccountPersonalInfo {
    pub profile: Result<ProviderProfileStatistics, AdminError>,
    pub subscription: Option<ProviderSubscription>,
}

/// Provider 官方个人资料中的累计摘要
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderProfileStatisticsSummary {
    pub total_text_tokens: Option<u64>,
    pub peak_tokens: Option<u64>,
    pub longest_task_duration_ms: Option<u64>,
    pub current_streak_days: Option<u64>,
    pub longest_streak_days: Option<u64>,
}

/// Provider 官方个人资料中的单日 Token bucket
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderProfileDailyUsage {
    pub date: NaiveDate,
    pub tokens: u64,
}

/// Provider 官方个人资料中的插件或 Skill 调用排行
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderProfileInvocation {
    pub invocation_type: String,
    pub plugin_id: Option<String>,
    pub plugin_name: Option<String>,
    pub skill_id: Option<String>,
    pub skill_name: Option<String>,
    pub usage_count: Option<u64>,
}

/// Provider 官方个人资料中的活动洞察
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderProfileActivityInsights {
    pub fast_mode_percent: Option<f64>,
    pub reasoning_effort: Option<String>,
    pub reasoning_effort_percent: Option<f64>,
    pub skills_explored: Option<u64>,
    pub total_skills_used: Option<u64>,
    pub total_threads: Option<u64>,
    pub invocations: Option<Vec<ProviderProfileInvocation>>,
}

/// Provider 已解释的官方个人资料统计
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderProfileStatistics {
    pub display_name: Option<String>,
    pub username: Option<String>,
    pub image_url: Option<String>,
    pub has_stats_error: bool,
    pub summary: ProviderProfileStatisticsSummary,
    pub daily_usage: Option<Vec<ProviderProfileDailyUsage>>,
    pub activity_insights: ProviderProfileActivityInsights,
}

/// Provider 头像正文的中立字节流；公共层不解释 MIME，也不限制总字节数
pub type ProviderProfileAvatarStream =
    Pin<Box<dyn Stream<Item = Result<Bytes, ProviderProfileAvatarStreamError>> + Send + 'static>>;

/// Provider 头像流在响应开始后的通用失败，不携带上游 URL 或正文
#[derive(Debug, thiserror::Error)]
#[error("provider profile avatar stream failed")]
pub struct ProviderProfileAvatarStreamError;

/// Provider 已校验并打开的官方头像响应
pub struct ProviderProfileAvatar {
    pub content_type: Option<String>,
    pub content_length: Option<u64>,
    pub etag: Option<String>,
    pub body: ProviderProfileAvatarStream,
}

impl fmt::Debug for ProviderProfileAvatar {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderProfileAvatar")
            .field("content_type", &self.content_type)
            .field("content_length", &self.content_length)
            .field("etag", &self.etag)
            .field("body", &"<stream>")
            .finish()
    }
}

/// Provider 返回的一张安全主动额度重置卡
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResetCredit {
    pub id: String,
    pub status: Option<String>,
    pub title: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub reset_type: Option<String>,
}

/// Provider 主动额度重置卡列表
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResetCredits {
    pub available_count: u64,
    pub credits: Vec<ProviderResetCredit>,
}

/// 一次主动额度重置卡消费命令
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumeProviderResetCredit {
    pub account_id: ProviderAccountId,
    pub credit_id: Option<String>,
    pub redeem_request_id: Uuid,
}

/// Provider 返回的主动额度重置卡消费结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResetCreditResult {
    pub code: String,
    pub credit: Option<ProviderResetCredit>,
}

/// 用额度观测补齐缺失的套餐 ID，只采用与账号套餐相符的描述
pub fn resolve_observed_plan<'a>(
    account_plan_type: &mut Option<String>,
    observed_type: Option<&str>,
    observed_display: Option<&'a str>,
) -> Option<&'a str> {
    let observed_type = explicit_plan_type(observed_type);
    if explicit_plan_type(account_plan_type.as_deref()).is_none() {
        *account_plan_type = observed_type.map(str::to_owned);
    }
    observed_display.filter(|_| {
        observed_type
            .is_none_or(|id| Some(id.trim()) == account_plan_type.as_deref().map(str::trim))
    })
}

impl ProviderQuota {
    /// 选择账号用量统计窗口，同时返回展示所需的周期事实
    ///
    /// 周/月额度使用边界完整、可归属到整个账号的窗口
    /// 周优先于月，同周期保持 Provider 投影顺序
    /// Provider 提供的无固定重置点的滚动日统计可独立展示
    #[must_use]
    pub fn usage_window(&self) -> Option<(&ProviderQuotaWindow, AccountUsagePeriod)> {
        self.usage_windows()
            .filter(|(window, _)| window.local_usage.is_some())
            .min_by_key(|(_, period)| *period)
            .or_else(|| {
                self.windows
                    .iter()
                    .find(|window| {
                        window.local_usage_attribution == QuotaLocalUsageAttribution::AccountWide
                            && window.window_seconds == Some(86_400)
                            && window.reset_at.is_none()
                            && window.local_usage.is_some()
                    })
                    .map(|window| (window, AccountUsagePeriod::Daily))
            })
    }

    /// 互联账号按最长的 Key 消费周期统计本地用量，池内账号窗口不代表此 Key 的周期
    #[must_use]
    pub(crate) fn upstream_usage(&self) -> (Option<AccountUsage>, AccountUsagePeriod) {
        let window = self
            .windows
            .iter()
            .filter(|window| {
                window
                    .upstream
                    .as_ref()
                    .is_some_and(|upstream| upstream.amount.is_some())
                    && window.window_seconds.is_some_and(|seconds| seconds > 0)
            })
            .max_by_key(|window| window.window_seconds);
        // 未开启的消费窗口仍保留周期，不能借用更短窗口或历史累计
        let period = match window.and_then(|window| window.window_seconds) {
            Some(86_400) => AccountUsagePeriod::Daily,
            Some(604_800) => AccountUsagePeriod::Weekly,
            _ => AccountUsagePeriod::Quota,
        };
        (window.and_then(|window| window.local_usage.clone()), period)
    }

    /// 周/月额度的归属规则，供额度周期统计与容量预测共用
    pub(crate) fn usage_windows(
        &self,
    ) -> impl Iterator<Item = (&ProviderQuotaWindow, AccountUsagePeriod)> {
        self.windows.iter().filter_map(|window| {
            if window.local_usage_attribution != QuotaLocalUsageAttribution::AccountWide
                || window.reset_at.is_none()
            {
                return None;
            }
            let seconds = window.window_seconds?;
            let period = if is_week_window(seconds) {
                AccountUsagePeriod::Weekly
            } else if window.group == "monthly" && seconds >= 7 * 24 * 60 * 60 {
                AccountUsagePeriod::Monthly
            } else {
                return None;
            };
            Some((window, period))
        })
    }

    /// 返回 Dashboard 使用的代表性额度比例
    ///
    /// 优先使用覆盖账号全部请求的窗口；同一归属范围内再依次使用短周期、周、月
    /// 和其它窗口，同一优先级取较高的已用比例
    /// 这里只解释跨 Provider 共享的窗口
    /// 语义，绝不读取 Provider 私有 JSON
    #[must_use]
    pub fn representative_used_percent(&self) -> Option<f64> {
        self.representative_used_window()
            .map(|(_, used_percent)| used_percent)
    }

    /// 选择 Dashboard 展示的真实窗口；没有百分比时仍保留 Provider 的滚动窗口语义
    #[must_use]
    pub fn representative_window(&self) -> Option<&ProviderQuotaWindow> {
        self.representative_used_window()
            .map(|(index, _)| &self.windows[index])
            .or_else(|| {
                self.windows
                    .iter()
                    .enumerate()
                    .min_by_key(|(index, window)| (quota_usage_priority(window), *index))
                    .map(|(_, window)| window)
            })
    }

    /// 只对 Provider 已明确触顶的窗口展示满额，账号耗尽本身不能定位窗口
    pub fn apply_limit_reached_display(&mut self) {
        if self.limit_reached {
            for window in self
                .windows
                .iter_mut()
                .filter(|window| window.limit_reached)
            {
                window.used_percent = Some(100.0);
            }
        }
    }

    fn representative_used_window(&self) -> Option<(usize, f64)> {
        self.windows
            .iter()
            .enumerate()
            .filter_map(|window| {
                let (index, window) = window;
                let used_percent = window
                    .used_percent
                    .filter(|value| value.is_finite())
                    .map(|value| value.clamp(0.0, 100.0))?;
                Some((index, quota_usage_priority(window), used_percent))
            })
            .fold(
                None::<(usize, (u8, u8), f64)>,
                |selected, candidate| match selected {
                    Some(current)
                        if current.1 < candidate.1
                            || (current.1 == candidate.1 && current.2 >= candidate.2) =>
                    {
                        Some(current)
                    }
                    _ => Some(candidate),
                },
            )
            .map(|(index, _, used_percent)| (index, used_percent))
    }
}

fn quota_usage_priority(window: &ProviderQuotaWindow) -> (u8, u8) {
    let attribution = match window.local_usage_attribution {
        QuotaLocalUsageAttribution::AccountWide => 0,
        QuotaLocalUsageAttribution::Models(_) | QuotaLocalUsageAttribution::Unavailable => 1,
    };
    let duration = match window.group.as_str() {
        "shortTerm" if window.window_seconds.is_some_and(is_week_window) => 1,
        "shortTerm" => 0,
        "monthly" => 2,
        _ => 3,
    };
    (attribution, duration)
}

fn is_week_window(seconds: u64) -> bool {
    const WEEK_SECONDS: u64 = 7 * 24 * 60 * 60;
    seconds > 0 && seconds.abs_diff(WEEK_SECONDS) <= WEEK_SECONDS / 20
}

/// Provider 实时模型目录的一项
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderModel {
    pub daybreak: Vec<gateway_protocol::request::Daybreak>,
    pub id: UpstreamModelId,
    pub name: String,
}

/// Provider 实时模型目录
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderModels {
    pub models: Vec<ProviderModel>,
    pub observed_at: Option<DateTime<Utc>>,
}

/// Provider 原生模型目录正文；wire 语义由对应 Provider 拥有，公共层只搬运不解释字段
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderModelCatalogDocument {
    pub document: RawJsonPayload,
    pub model_count: usize,
    pub observed_at: DateTime<Utc>,
}

/// 插件账号回调的服务端过滤条件；Provider 缺省时跨全部已注册类型分页
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginAccountListQuery {
    pub provider_kind: Option<ProviderKind>,
    pub cursor: Option<ProviderAccountId>,
    pub limit: PageSize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginAccountPage {
    pub accounts: Vec<AccountRecord>,
    pub next_cursor: Option<ProviderAccountId>,
}

/// 原始凭据与当前账号 revision 的同一读取结果
#[derive(Clone, PartialEq)]
pub struct PluginAccountCredential {
    pub account: AccountRecord,
    pub provider_material: ProviderDocument,
}

impl fmt::Debug for PluginAccountCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PluginAccountCredential")
            .field("account", &self.account)
            .field("provider_material", &self.provider_material)
            .finish()
    }
}

/// Runtime 已完成 wire 校验、Admin 仍需绑定当前账号和 revision 的 prepared facts
#[derive(Debug, Clone, PartialEq)]
pub enum PreparedPluginAccountSave {
    Create(PreparedCredentialCreate),
    Replace {
        facts: PreparedCredentialRotationFacts,
        authentication_kind: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginAccountSaveResult {
    pub config_revision: Revision,
    pub account_id: ProviderAccountId,
    pub credential_revision: Revision,
}

/// Provider 执行 refresh 时所需的当前公共账号事实
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareCredentialRefresh {
    pub account: AccountRecord,
}

/// Provider 敏感导出结果
pub struct ProviderExport {
    pub provider_kind: ProviderKind,
    pub account_ids: Vec<ProviderAccountId>,
    pub document: ProviderDocument,
}

/// 判断账号能否导出凭据所需的公开事实
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialExportScope {
    pub provider_kind: ProviderKind,
    pub authentication_kind: String,
}

/// Store 为 Provider 导出序列化准备的最小输入；material 对公共层保持不透明
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderExportCredentialInput {
    pub account: AccountRecord,
    pub provider_material: ProviderDocument,
}

impl fmt::Debug for ProviderExport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderExport")
            .field("provider_kind", &self.provider_kind)
            .field("account_ids", &self.account_ids)
            .field("document", &self.document)
            .finish()
    }
}

/// 统一账号目录的一行完整结果
#[derive(Debug, Clone, PartialEq)]
pub struct AccountDirectoryItem {
    /// 只返回确认过的档位，逐模型资格由账号模型目录提供
    pub daybreak: Vec<gateway_protocol::request::Daybreak>,
    pub schedule_duty: Option<gateway_core::account::duty::ScheduleDuty>,
    pub model_cooldowns: Vec<gateway_core::provider_ports::ProviderScopedCooldown>,
    pub platform_icon: Option<String>,
    pub protection_rules: Vec<gateway_core::account::AccountProtectionMatch>,
    pub account: AccountRecord,
    pub capacity: super::accounts::AccountCapacity,
    pub capabilities: super::accounts::ProviderAccountCapabilities,
    /// Provider 提供的套餐展示名称；未识别到套餐时为空
    pub plan_type_display: Option<String>,
    pub projection: gateway_core::account::AccountStatusProjection,
    pub usage: Option<super::accounts::AccountUsage>,
    /// Admin 选择的本地统计周期，不要求存在对应的上游额度窗口
    pub usage_period: AccountUsagePeriod,
    pub quota: ProviderQuota,
}

/// 统一账号目录页
#[derive(Debug, Clone, PartialEq)]
pub struct AccountDirectoryPage {
    pub config_revision: Revision,
    pub items: Vec<AccountDirectoryItem>,
    pub total: u64,
    pub summary: AccountSummary,
}

/// 凭据刷新提交后的完整账号结果
#[derive(Debug, Clone, PartialEq)]
pub struct AccountRefreshResult {
    pub config_revision: Revision,
    pub account: AccountDirectoryItem,
}

/// 多 Provider 导出文档集合
pub struct AccountExportBundle {
    pub exported_at: DateTime<Utc>,
    pub documents: Vec<ProviderExport>,
}

impl fmt::Debug for AccountExportBundle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountExportBundle")
            .field("exported_at", &self.exported_at)
            .field("document_count", &self.documents.len())
            .finish()
    }
}
