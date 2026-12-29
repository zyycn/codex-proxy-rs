//! OpenAI Skydive 语音通话预检、Statsig 身份对齐、信令、活跃通话占用与反馈释放

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use futures::future::BoxFuture;
use gateway_core::account::{
    GroupFeature, MAX_SESSION_AFFINITY_TTL, ProviderAccount, ProviderAccountId,
};
use gateway_core::engine::AttemptContext;
use gateway_core::engine::middleware::MiddlewareHeader;
use gateway_core::engine::provider::{
    EventStream, ProviderCallMetadata, ProviderSelectionObservation, ProviderStream,
};
use gateway_core::error::{ProviderError, ProviderErrorKind};
use gateway_core::event::{
    FinishReason, GatewayEvent, ProtocolWireEvent, ProviderEvent, ResponseMeta,
};
use gateway_core::operation::{
    Operation, OperationKind, ProviderHttpHeader, ProviderHttpMethod, ProviderHttpRequest,
};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::provider_ports::{
    ProviderSessionAffinityKey, ProviderStoreError, ResourceUpdate,
};
use gateway_core::routing::ProviderKind;
use gateway_core::upstream::{UpstreamSendState, UpstreamTransport};
use gateway_protocol::openai::OPENAI_PROTOCOL;
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;
use uuid::Uuid;

use super::execution::{build_cookie_header, codex_request_context};
use super::resources::{Binding, ResourceBindings, store_error};
use super::*;
use crate::credential::{
    CodexSelectionModel, CodexSessionAffinity, MediaAccess, PreLeaseAccountCheck,
    SelectCodexProviderEndpointCredential, derive_skydive_session_affinity,
};
use crate::transport::{
    SKYDIVE_FEEDBACK_COMPLETE_PATH, SKYDIVE_REALTIME_SD_PATH, SKYDIVE_STATSIG_INITIALIZE_URL,
    SKYDIVE_TBO_PRIMARY_PATH, SKYDIVE_WHAM_USAGE_PATH,
};

const SKYDIVE_REALTIME_SD_ENDPOINT: &str = "skydive-realtime-sd";
const SKYDIVE_FEEDBACK_COMPLETE_ENDPOINT: &str = "skydive-feedback-complete";
const SKYDIVE_TBO_PRIMARY_ENDPOINT: &str = "skydive-tbo-primary";
const SKYDIVE_WHAM_USAGE_ENDPOINT: &str = "skydive-wham-usage";
const SKYDIVE_AB_INITIALIZE_ENDPOINT: &str = "skydive-ab-initialize";
const SKYDIVE_CALL_DOMAIN: &str = "skydive-call";
const SKYDIVE_CALL_OWNER_DOMAIN: &str = "skydive-call-owner";
const SKYDIVE_CALL_INGRESS_DOMAIN: &str = "skydive-call-ingress";
const SKYDIVE_CALL_SEQ_DOMAIN: &str = "skydive-call-seq";
const SKYDIVE_CALL_PENDING_TTL: Duration = Duration::from_secs(60);
const SKYDIVE_CALL_PENDING_RENEW_INTERVAL: Duration = Duration::from_secs(20);
const SKYDIVE_CALL_ACTIVE_TTL: Duration = Duration::from_secs(15 * 60);
const SKYDIVE_CONFLICT_TTL: Duration = Duration::from_secs(5 * 60);
const SKYDIVE_BUSY_RETRY_AFTER: Duration = Duration::from_secs(15);
const MAX_CAS_ATTEMPTS: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkydiveEndpoint {
    RealtimeSd,
    FeedbackComplete,
    TboPrimary,
    WhamUsage,
    AbInitialize,
}

impl SkydiveEndpoint {
    fn parse(endpoint: &str) -> Option<Self> {
        match endpoint {
            SKYDIVE_REALTIME_SD_ENDPOINT => Some(Self::RealtimeSd),
            SKYDIVE_FEEDBACK_COMPLETE_ENDPOINT => Some(Self::FeedbackComplete),
            SKYDIVE_TBO_PRIMARY_ENDPOINT => Some(Self::TboPrimary),
            SKYDIVE_WHAM_USAGE_ENDPOINT => Some(Self::WhamUsage),
            SKYDIVE_AB_INITIALIZE_ENDPOINT => Some(Self::AbInitialize),
            _ => None,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::RealtimeSd => SKYDIVE_REALTIME_SD_ENDPOINT,
            Self::FeedbackComplete => SKYDIVE_FEEDBACK_COMPLETE_ENDPOINT,
            Self::TboPrimary => SKYDIVE_TBO_PRIMARY_ENDPOINT,
            Self::WhamUsage => SKYDIVE_WHAM_USAGE_ENDPOINT,
            Self::AbInitialize => SKYDIVE_AB_INITIALIZE_ENDPOINT,
        }
    }

    const fn expected_method(self) -> ProviderHttpMethod {
        match self {
            Self::TboPrimary | Self::WhamUsage => ProviderHttpMethod::Get,
            Self::RealtimeSd | Self::FeedbackComplete | Self::AbInitialize => {
                ProviderHttpMethod::Post
            }
        }
    }

    const fn http_method(self) -> Method {
        match self {
            Self::TboPrimary | Self::WhamUsage => Method::GET,
            Self::RealtimeSd | Self::FeedbackComplete | Self::AbInitialize => Method::POST,
        }
    }

    const fn uses_statsig_origin(self) -> bool {
        matches!(self, Self::AbInitialize)
    }
}

pub(super) fn is_skydive_endpoint(endpoint: &str) -> bool {
    SkydiveEndpoint::parse(endpoint).is_some()
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
enum SkydiveCallPhase {
    Pending {
        confirmed: bool,
        // 旧通话的反馈可以在重拨等待期间返回，回滚时必须恢复当前状态
        prior: SkydivePriorCall,
    },
    Active,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
enum SkydivePriorCall {
    None,
    Closing(Box<SkydivePriorClosing>),
    ConflictUntil(SystemTime),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SkydivePriorClosing {
    owner: SkydiveCallOwner,
    feedback: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
enum SkydiveCallState {
    Call {
        #[serde(flatten)]
        owner: SkydiveCallOwner,
        phase: SkydiveCallPhase,
        // 未完成的反馈使 Pending 或 Active 进入关闭中，每次失败只能撤销自己的标记
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        feedback: BTreeMap<String, String>,
    },
    Conflict,
}

impl SkydiveCallState {
    // 挂断或重拨可能回滚，期间保留原通话的归属，但不能据此发起重协商
    fn established_owner(&self) -> Option<&SkydiveCallOwner> {
        match self {
            Self::Call {
                owner,
                phase: SkydiveCallPhase::Active,
                ..
            } => Some(owner),
            Self::Call {
                phase:
                    SkydiveCallPhase::Pending {
                        prior: SkydivePriorCall::Closing(prior),
                        ..
                    },
                ..
            } => Some(&prior.owner),
            _ => None,
        }
    }
}

impl Binding<SkydiveCallState> {
    fn pending_for(&self, call_id: &str) -> bool {
        matches!(&self.record.data, SkydiveCallState::Call {
            owner, phase: SkydiveCallPhase::Pending { .. }, ..
        } if owner.call_id == call_id)
    }

    fn active_call(
        &self,
        account: &ProviderAccount,
        client_key: &ClientApiKeyId,
    ) -> Option<&SkydiveCallOwner> {
        match &self.record.data {
            SkydiveCallState::Call {
                owner,
                phase: SkydiveCallPhase::Active,
                feedback,
            } if feedback.is_empty() && self.matches(account) && self.owned_by(client_key) => {
                Some(owner)
            }
            _ => None,
        }
    }

    fn blocks(
        &self,
        endpoint: SkydiveEndpoint,
        account: &ProviderAccount,
        client_key: &ClientApiKeyId,
        session: &str,
        effective: bool,
    ) -> bool {
        if !self.matches(account) {
            return false;
        }
        match &self.record.data {
            SkydiveCallState::Conflict => true,
            SkydiveCallState::Call {
                phase: SkydiveCallPhase::Pending { .. },
                ..
            } if endpoint == SkydiveEndpoint::RealtimeSd => true,
            SkydiveCallState::Call { owner, .. } => {
                !self.owned_by(client_key)
                    || (owner.effective_session != session
                        && (effective || owner.ingress_session != session))
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SkydiveCallOwner {
    call_id: String,
    generation: u64,
    ingress_session: String,
    effective_session: String,
}

// 反向索引只随主归属保存，新增入口不改变账号占用中的通话身份
#[derive(Serialize, Deserialize)]
struct SkydiveOwnerIndex {
    #[serde(flatten)]
    owner: SkydiveCallOwner,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extra_ingress: Vec<String>,
}

impl SkydiveCallOwner {
    // 同一次协商的重试复用序号，但不能替换已建连的另一通话
    fn supersedes(&self, other: &Self) -> bool {
        self.generation > other.generation
            || (self.generation == other.generation && self.call_id != other.call_id)
    }
}

/// 入站提示只在列表完整时用于快速定位，超出上限后由 Attempt 确认生效会话
const MAX_INGRESS_ALIAS_ENTRIES: usize = 8;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SkydiveIngressEntry {
    account: String,
    identity: String,
    owner: SkydiveCallOwner,
}

impl SkydiveIngressEntry {
    // 账号占用确定通话身份，索引先于账号确认发布改写目标，确认后以账号记录为准
    async fn pending_source(
        &self,
        resources: &ResourceBindings,
        client: &ClientApiKeyId,
    ) -> Result<Option<(PinnedCallSource, bool)>, ProviderError> {
        let current = resources
            .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, &self.account)
            .await
            .map_err(|_| store_error(UpstreamSendState::NotSent))?;
        let Some(binding) = current.filter(|binding| {
            binding.owned_by(client)
                && binding.account.as_str() == self.account
                && binding.identity() == self.identity
        }) else {
            return Ok(None);
        };
        let SkydiveCallState::Call { owner, phase, .. } = binding.record.data else {
            return Ok(None);
        };
        if owner.call_id != self.owner.call_id {
            return Ok(None);
        }
        let provisional = matches!(
            phase,
            SkydiveCallPhase::Pending {
                confirmed: false,
                ..
            }
        );
        let owner = if provisional {
            self.owner.clone()
        } else {
            owner
        };
        let unresolved = provisional && owner.effective_session == owner.ingress_session;
        Ok(Some((
            PinnedCallSource {
                account: binding.account,
                identity: self.identity.clone(),
                owner,
            },
            unresolved,
        )))
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SkydiveIngressAliases {
    entries: Vec<SkydiveIngressEntry>,
    // 活跃别名溢出后无法从剩余条目推断唯一归属，标记随共享入口续期或过期
    #[serde(default)]
    incomplete: bool,
}

#[derive(Clone)]
struct SkydiveCallBinding {
    resources: ResourceBindings,
    client_key: ClientApiKeyId,
    account: ProviderAccount,
    owner: SkydiveCallOwner,
    ttl: Duration,
}

impl SkydiveCallBinding {
    // 在途首拨和正式归属分开，失败或取消只清理对应通话
    async fn update_pending_index(&self, register: bool) -> Result<(), ProviderError> {
        let owner = &self.owner;
        let mut sessions = vec![owner.effective_session.as_str()];
        if owner.ingress_session != owner.effective_session && !owner.ingress_session.is_empty() {
            sessions.push(&owner.ingress_session);
        }
        for session in sessions {
            update_pending_session(
                &self.resources,
                &self.account,
                &self.client_key,
                owner,
                self.ttl,
                session,
                register,
            )
            .await?;
        }
        Ok(())
    }
}

// 临时索引既覆盖在途首拨，也能在新增入口写入连续失败时按通话身份定位反馈
async fn update_pending_session(
    resources: &ResourceBindings,
    account: &ProviderAccount,
    client_key: &ClientApiKeyId,
    owner: &SkydiveCallOwner,
    ttl: Duration,
    session: &str,
    register: bool,
) -> Result<(), ProviderError> {
    let index = format!("pending:{session}");
    let key = resources
        .key(SKYDIVE_CALL_INGRESS_DOMAIN, &index)
        .map_err(|_| store_error(UpstreamSendState::NotSent))?;
    let mut attempts = 0;
    loop {
        let current = resources
            .load::<SkydiveIngressAliases>(SKYDIVE_CALL_INGRESS_DOMAIN, &index)
            .await
            .map_err(|_| store_error(UpstreamSendState::NotSent))?;
        let mut entries = match &current {
            Some(existing) if existing.owned_by(client_key) => existing.record.data.entries.clone(),
            Some(_) => return Err(store_error(UpstreamSendState::NotSent)),
            None => Vec::new(),
        };
        let before = entries.len();
        entries.retain(|e| e.owner.call_id != owner.call_id);
        if register {
            if entries.len() >= MAX_INGRESS_ALIAS_ENTRIES {
                // 只有已失效的条目和已另建生效会话索引的提示可以回收
                let mut available = None;
                for (i, entry) in entries.iter().enumerate() {
                    if entry
                        .pending_source(resources, client_key)
                        .await?
                        .is_none_or(|(source, unresolved)| {
                            !unresolved && source.owner.effective_session != session
                        })
                    {
                        available = Some(i);
                        break;
                    }
                }
                let Some(slot) = available else {
                    return Err(provider_error(
                        ProviderErrorKind::AccountCapacityUnavailable,
                        UpstreamSendState::NotSent,
                    )
                    .with_retry_after(SKYDIVE_BUSY_RETRY_AFTER)
                    .with_retry_prohibited());
                };
                entries.remove(slot);
            }
            entries.push(SkydiveIngressEntry {
                account: account.id().as_str().to_owned(),
                identity: crate::request_identity::oauth_identity_key(account),
                owner: owner.clone(),
            });
        } else if before == entries.len() {
            break;
        }
        let empty = entries.is_empty();
        let value = resources
            .encode(
                account,
                client_key,
                SkydiveIngressAliases {
                    entries,
                    incomplete: false,
                },
            )
            .map_err(|_| store_error(UpstreamSendState::NotSent))?;
        let update = match &current {
            None => ResourceUpdate::Create { value: &value, ttl },
            Some(existing) if empty => ResourceUpdate::Remove {
                expected: &existing.raw,
            },
            Some(existing) => ResourceUpdate::ReplaceWithTtl {
                expected: &existing.raw,
                value: &value,
                ttl,
            },
        };
        if resources
            .update(&key, update)
            .await
            .map_err(|_| store_error(UpstreamSendState::NotSent))?
        {
            break;
        }
        attempts += 1;
        if attempts == MAX_CAS_ATTEMPTS {
            return Err(store_error(UpstreamSendState::NotSent));
        }
    }
    Ok(())
}

#[derive(Clone)]
struct PinnedCallSource {
    account: ProviderAccountId,
    identity: String,
    owner: SkydiveCallOwner,
}

impl From<Binding<SkydiveCallOwner>> for PinnedCallSource {
    fn from(binding: Binding<SkydiveCallOwner>) -> Self {
        Self {
            identity: binding.identity().to_owned(),
            account: binding.account,
            owner: binding.record.data,
        }
    }
}

impl PinnedCallSource {
    fn matches(&self, account: &ProviderAccount) -> bool {
        self.account == *account.id()
            && self.identity == crate::request_identity::oauth_identity_key(account)
    }
}

/// 识别排除其他会话占用账号后因剩余候选耗尽产生的选号错误，保留存储、取消与策略拒绝错误原样传递
fn exhausted_after_skydive_exclusion(error: &CredentialSelectionError) -> Option<Option<Duration>> {
    match error {
        CredentialSelectionError::NoEligibleCredential
        | CredentialSelectionError::QuotaExhausted { .. }
        | CredentialSelectionError::QueueRejected(_)
        | CredentialSelectionError::SessionPolicyRestricted => Some(None),
        CredentialSelectionError::CapacityUnavailable { retry_after } => Some(*retry_after),
        _ => None,
    }
}

enum DialSequence {
    Allocate,
    Observe,
    // 归属和关闭记录晚于入场写入，计数寿命须覆盖最后一笔记录
    Retain(u64),
}

// 按仓储允许的最长时间保留计数，缩短单次亲和策略不会重置其他会话的顺序
async fn dial_sequence(
    resources: &ResourceBindings,
    client_key: &ClientApiKeyId,
    operation: DialSequence,
) -> Result<u64, ProviderError> {
    let failure = || {
        store_error(match operation {
            DialSequence::Retain(_) => UpstreamSendState::Sent,
            _ => UpstreamSendState::NotSent,
        })
    };
    let key = resources
        .key(
            SKYDIVE_CALL_SEQ_DOMAIN,
            &format!("dial:{}", client_key.as_str()),
        )
        .map_err(|_| failure())?;
    // 多会话共享计数，竞争重读受存储超时约束，不在持有账号租约时排队
    tokio::time::timeout(crate::credential::SESSION_AFFINITY_TIMEOUT, async {
        loop {
            let raw = resources.load_raw(&key).await.map_err(|_| failure())?;
            let previous = match raw.as_deref() {
                Some(bytes) => u64::from_be_bytes(bytes.try_into().map_err(|_| failure())?),
                None => 0,
            };
            let next = match operation {
                DialSequence::Observe => return Ok(previous),
                DialSequence::Allocate => previous.saturating_add(1),
                DialSequence::Retain(generation) => previous.max(generation),
            };
            let value = next.to_be_bytes();
            let update = match &raw {
                None => ResourceUpdate::Create {
                    value: &value,
                    ttl: MAX_SESSION_AFFINITY_TTL,
                },
                Some(expected) => ResourceUpdate::ReplaceWithTtl {
                    expected,
                    value: &value,
                    ttl: MAX_SESSION_AFFINITY_TTL,
                },
            };
            if resources
                .update(&key, update)
                .await
                .map_err(|_| failure())?
            {
                return Ok(next);
            }
        }
    })
    .await
    .map_err(|_| failure())?
}

// 已完成的挂断与发包中的挂断共享同一版本，提交时原子推进关闭范围，失败只撤销本次标记
#[derive(Default, Serialize, Deserialize)]
struct SkydiveCloseState {
    through: u64,
    sending: BTreeMap<String, u64>,
}

enum CloseAction {
    Sending,
    Cancel,
    Complete,
}

fn spawn_pending_renewal(
    resources: ResourceBindings,
    account_id: ProviderAccountId,
    key: ProviderSessionAffinityKey,
    call_id: String,
    mut expected: Vec<u8>,
) -> Option<tokio::sync::oneshot::Sender<()>> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
    drop(handle.spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = &mut stopped => break,
                () = tokio::time::sleep(SKYDIVE_CALL_PENDING_RENEW_INTERVAL) => {}
            }
            for _ in 0..MAX_CAS_ATTEMPTS {
                match resources
                    .update(
                        &key,
                        ResourceUpdate::Touch {
                            expected: &expected,
                            ttl: SKYDIVE_CALL_PENDING_TTL,
                        },
                    )
                    .await
                {
                    Ok(true) | Err(_) => break,
                    Ok(false) => {
                        // 确认版本或标记挂断可能已经写入而调用方尚未恢复，以存储中同一首拨的版本为准
                        match resources
                            .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, account_id.as_str())
                            .await
                        {
                            Ok(Some(current)) if current.pending_for(&call_id) => {
                                expected = current.raw
                            }
                            Ok(_) => return,
                            Err(_) => break,
                        }
                    }
                }
            }
        }
    }));
    Some(stop)
}

/// 将 Statsig 初始化请求中的用户与账号标识收敛到所选 OAuth 账号，其余设备与元数据原样保留
fn scope_statsig_initialize_body(
    body: &[u8],
    account: &ProviderAccount,
) -> Result<Bytes, ProviderError> {
    let invalid =
        || ProviderError::invalid_request("Statsig initialize request body must be a JSON object.");
    let mut payload = serde_json::from_slice::<Map<String, Value>>(body).map_err(|_| invalid())?;
    if !payload.get("user").is_some_and(Value::is_object) {
        payload.insert("user".to_owned(), Value::Object(Map::new()));
    }
    let Some(Value::Object(user)) = payload.get_mut("user") else {
        return Err(invalid());
    };
    for private_key in ["email", "ip", "privateAttributes", "private_attributes"] {
        user.remove(private_key);
    }
    if let Some(user_id) = account.upstream_user_id().filter(|value| !value.is_empty()) {
        user.insert("userID".to_owned(), Value::String(user_id.to_owned()));
    } else {
        user.remove("userID");
    }
    if let Some(account_id) = account
        .upstream_account_id()
        .filter(|value| !value.is_empty())
    {
        if !user.get("customIDs").is_some_and(Value::is_object) {
            user.insert("customIDs".to_owned(), Value::Object(Map::new()));
        }
        if let Some(Value::Object(custom_ids)) = user.get_mut("customIDs") {
            custom_ids.insert(
                "account_id".to_owned(),
                Value::String(account_id.to_owned()),
            );
        }
    } else if let Some(Value::Object(custom_ids)) = user.get_mut("customIDs") {
        custom_ids.remove("account_id");
    }
    serde_json::to_vec(&payload)
        .map(Bytes::from)
        .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent))
}

enum ClaimOutcome {
    Claimed(Box<SkydiveCallReservation>),
    OccupiedByOther,
}

async fn call_closure(
    resources: &ResourceBindings,
    client_key: &ClientApiKeyId,
    session: &str,
) -> Result<SkydiveCloseState, ProviderStoreError> {
    Ok(resources
        .load::<SkydiveCloseState>(SKYDIVE_CALL_SEQ_DOMAIN, session)
        .await?
        .filter(|record| record.owned_by(client_key))
        .map(|record| record.record.data)
        .unwrap_or_default())
}

async fn is_generation_already_closed(
    resources: &ResourceBindings,
    client_key: &ClientApiKeyId,
    effective_session: &str,
    generation: u64,
) -> Result<bool, ProviderStoreError> {
    if effective_session.is_empty() || generation == 0 {
        return Ok(false);
    }
    Ok(call_closure(resources, client_key, effective_session)
        .await?
        .through
        >= generation)
}

fn unavailable_before_send() -> ProviderError {
    provider_error(
        ProviderErrorKind::AccountCapacityUnavailable,
        UpstreamSendState::NotSent,
    )
    .with_retry_prohibited()
}

async fn ensure_call_open(
    resources: &ResourceBindings,
    client_key: &ClientApiKeyId,
    session: &str,
    generation: u64,
    pending: bool,
) -> Result<(), ProviderError> {
    if session.is_empty() || generation == 0 {
        return Ok(());
    }
    let closed = call_closure(resources, client_key, session)
        .await
        .map_err(|_| store_error(UpstreamSendState::NotSent))?;
    if closed.through >= generation
        || pending && closed.sending.values().any(|cutoff| *cutoff >= generation)
    {
        return Err(unavailable_before_send());
    }
    Ok(())
}

impl SkydiveCallBinding {
    // 冷流等待消费或出站插件执行期间，挂断可能已成功，也可能已有别的通话接手
    async fn verify_before_send(&self) -> Result<(), ProviderError> {
        // 账号预占和会话主归属独立存储，另一账号可能已先完成更新一代的首拨
        let (current, primary) = tokio::try_join!(
            self.resources
                .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, self.account.id().as_str()),
            self.resources
                .load::<SkydiveCallOwner>(SKYDIVE_CALL_OWNER_DOMAIN, &self.owner.effective_session),
        )
        .map_err(|_| store_error(UpstreamSendState::NotSent))?;
        if primary.is_some_and(|binding| {
            !binding.owned_by(&self.client_key) || binding.record.data.supersedes(&self.owner)
        }) {
            return Err(unavailable_before_send());
        }
        let Some(SkydiveCallState::Call { owner, phase, .. }) = current
            .filter(|binding| binding.matches(&self.account) && binding.owned_by(&self.client_key))
            .map(|binding| binding.record.data)
        else {
            return Err(unavailable_before_send());
        };
        // 重拨预占暂时覆盖关闭中的原通话，是否已挂断仍以原通话的代数为准
        if owner != self.owner
            && !matches!(
                &phase,
                SkydiveCallPhase::Pending { prior: SkydivePriorCall::Closing(prior), .. } if prior.owner == self.owner
            )
        {
            return Err(unavailable_before_send());
        }
        ensure_call_open(
            &self.resources,
            &self.client_key,
            &self.owner.effective_session,
            self.owner.generation,
            owner == self.owner && matches!(phase, SkydiveCallPhase::Pending { .. }),
        )
        .await
    }

    async fn rollback_pending(&self) {
        // 只有明确的挂断记录才能撤销原通话，重复读取仍失败时保留占用
        let closed = async |owner: &SkydiveCallOwner| {
            for _ in 0..MAX_CAS_ATTEMPTS {
                if let Ok(closed) = is_generation_already_closed(
                    &self.resources,
                    &self.client_key,
                    &owner.effective_session,
                    owner.generation,
                )
                .await
                {
                    return closed;
                }
            }
            false
        };
        for _ in 0..MAX_CAS_ATTEMPTS {
            let current = match self
                .resources
                .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, self.account.id().as_str())
                .await
            {
                Ok(Some(current)) => current,
                Ok(None) => return,
                Err(_) => continue,
            };
            if !current.matches(&self.account) || !current.owned_by(&self.client_key) {
                return;
            }
            let SkydiveCallState::Call {
                owner,
                phase: SkydiveCallPhase::Pending { prior, .. },
                ..
            } = current.record.data
            else {
                return;
            };
            if owner.call_id != self.owner.call_id {
                return;
            }
            let restore = match prior {
                SkydivePriorCall::Closing(prior) if !closed(&prior.owner).await => Some((
                    SkydiveCallState::Call {
                        owner: prior.owner,
                        phase: SkydiveCallPhase::Active,
                        feedback: prior.feedback,
                    },
                    SKYDIVE_CALL_ACTIVE_TTL,
                )),
                // 冷却从原通话收到冲突时计算，重拨耗尽冷却时间后直接释放
                SkydivePriorCall::ConflictUntil(until) => until
                    .duration_since(SystemTime::now())
                    .ok()
                    .filter(|ttl| ttl.as_millis() > 0)
                    .map(|ttl| (SkydiveCallState::Conflict, ttl.min(SKYDIVE_CONFLICT_TTL))),
                _ => None,
            };
            let value;
            let update = match &restore {
                Some((state, ttl)) => {
                    let Ok(encoded) = self
                        .resources
                        .encode(&self.account, &self.client_key, state)
                    else {
                        return;
                    };
                    value = encoded;
                    ResourceUpdate::ReplaceWithTtl {
                        expected: &current.raw,
                        value: &value,
                        ttl: *ttl,
                    }
                }
                None => ResourceUpdate::Remove {
                    expected: &current.raw,
                },
            };
            match self.resources.update(&current.key, update).await {
                Ok(true) => {}
                Ok(false) | Err(_) => continue,
            }
            if let Some((SkydiveCallState::Call { owner, .. }, _)) = restore
                && closed(&owner).await
            {
                let _ = remove_call_if_matches(
                    &self.resources,
                    self.account.id(),
                    &crate::request_identity::oauth_identity_key(&self.account),
                    &self.client_key,
                    &owner,
                )
                .await;
            }
            return;
        }
    }
}

/// 预占存活期间续期，撤销时按通话身份恢复可能被重拨覆盖的旧通话
struct SkydiveCallReservation {
    binding: Box<SkydiveCallBinding>,
    key: ProviderSessionAffinityKey,
    stop_renew: Option<tokio::sync::oneshot::Sender<()>>,
    renegotiation_ingress: Option<String>,
    prior_session: Option<String>,
    indexed: bool,
    rollback_on_drop: bool,
}

impl SkydiveCallReservation {
    fn existing_call(&self) -> Option<&SkydiveCallOwner> {
        self.is_renegotiation().then_some(&self.binding.owner)
    }

    const fn is_renegotiation(&self) -> bool {
        self.renegotiation_ingress.is_some()
    }

    fn stop_renewal(&mut self) {
        drop(self.stop_renew.take());
    }

    // 改写后只沿用同一生效会话的反馈，重拨覆盖的旧通话始终以共享存储为准
    async fn confirm_pending(&mut self, session: &str) -> Result<bool, ProviderError> {
        let target = &mut self.binding;
        if target.owner.effective_session != session {
            target.owner.effective_session = session.to_owned();
            target.update_pending_index(true).await?;
        }
        let failure = || store_error(UpstreamSendState::NotSent);
        for _ in 0..MAX_CAS_ATTEMPTS {
            let Some(mut current) = target
                .resources
                .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, target.account.id().as_str())
                .await
                .map_err(|_| failure())?
            else {
                break;
            };
            if !current.matches(&target.account) || !current.owned_by(&target.client_key) {
                break;
            }
            let SkydiveCallState::Call {
                owner,
                phase: SkydiveCallPhase::Pending { confirmed, .. },
                feedback,
            } = &mut current.record.data
            else {
                break;
            };
            if owner.call_id != target.owner.call_id {
                break;
            }
            feedback.retain(|_, target| target == session);
            let closing = !feedback.is_empty();
            owner.effective_session = session.to_owned();
            *confirmed = true;
            let value = current.encode_replacement().map_err(|_| failure())?;
            if target
                .resources
                .update(
                    &self.key,
                    ResourceUpdate::ReplaceWithTtl {
                        expected: &current.raw,
                        value: &value,
                        ttl: SKYDIVE_CALL_PENDING_TTL,
                    },
                )
                .await
                .map_err(|_| failure())?
            {
                // 确认前到达的挂断只能记录入场时序，确认后再按最终会话决定是否发送
                ensure_call_open(
                    &target.resources,
                    &target.client_key,
                    session,
                    target.owner.generation,
                    true,
                )
                .await?;
                return Ok(closing);
            }
        }
        Err(unavailable_before_send())
    }

    async fn clear_pending_index(&mut self) {
        if self.indexed {
            let _ = self.binding.update_pending_index(false).await;
            self.indexed = false;
        }
    }

    async fn transition_state(
        &mut self,
        mut state: SkydiveCallState,
        ttl: Duration,
    ) -> Result<bool, ProviderError> {
        let failure = || store_error(UpstreamSendState::Sent);
        self.rollback_on_drop = false;
        self.stop_renewal();
        let SkydiveCallBinding {
            resources,
            account,
            client_key,
            owner: target,
            ..
        } = self.binding.as_ref();
        let conflict = matches!(state, SkydiveCallState::Conflict);
        let promoting = !self.is_renegotiation() && !conflict;
        for _ in 0..MAX_CAS_ATTEMPTS {
            // 建连、续期和冲突冷却只重试本地状态转换，每轮重新核对占用，不重放上游请求
            let mut current = match resources
                .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, account.id().as_str())
                .await
            {
                Ok(Some(current)) => current,
                Ok(None) => return Ok(false),
                Err(_) => continue,
            };
            if !current.matches(account) || !current.owned_by(client_key) {
                return Ok(false);
            }
            if promoting && current.record.data.established_owner() == Some(target) {
                return Ok(true);
            }
            let SkydiveCallState::Call {
                owner,
                phase,
                feedback,
            } = &mut current.record.data
            else {
                return Ok(false);
            };
            let value;
            let update = if owner != target {
                // 重拨占用仍由新请求持有，旧通话的冲突只改变回滚结果，保留预占剩余寿命
                let SkydiveCallPhase::Pending { prior, .. } = phase else {
                    return Ok(false);
                };
                if !conflict
                    || !matches!(&*prior, SkydivePriorCall::Closing(old) if &old.owner == target)
                {
                    return Ok(false);
                }
                *prior = SkydivePriorCall::ConflictUntil(SystemTime::now() + ttl);
                value = current.encode_replacement().map_err(|_| failure())?;
                ResourceUpdate::Replace {
                    expected: &current.raw,
                    value: &value,
                }
            } else {
                match (self.is_renegotiation(), phase) {
                    // 挂断在途时不能续期覆盖反馈标记，但原通话收到的冲突仍需冷却
                    (true, SkydiveCallPhase::Active) if conflict || feedback.is_empty() => {}
                    (
                        false,
                        SkydiveCallPhase::Pending {
                            confirmed: true, ..
                        },
                    ) => {
                        // 首拨收到 201 时保留所有仍在途的反馈
                        if let SkydiveCallState::Call {
                            feedback: active, ..
                        } = &mut state
                        {
                            *active = std::mem::take(feedback);
                        }
                    }
                    _ => return Ok(false),
                }
                value = resources
                    .encode(account, client_key, &state)
                    .map_err(|_| failure())?;
                ResourceUpdate::ReplaceWithTtl {
                    expected: &current.raw,
                    value: &value,
                    ttl,
                }
            };
            if matches!(resources.update(&self.key, update).await, Ok(true)) {
                return Ok(true);
            }
        }
        // 最后一次写入也可能只有回执丢失，按通话身份复核
        if promoting
            && matches!(
                is_established_call(resources, account, client_key, &target.call_id).await,
                Ok(true)
            )
        {
            return Ok(true);
        }
        Err(failure())
    }

    // 已收到冲突响应，前台重试耗尽时只补做相同通话的冷却，迟到的响应不能覆盖重拨
    async fn cool_down(mut self) -> Result<(), ProviderError> {
        if self
            .transition_state(SkydiveCallState::Conflict, SKYDIVE_CONFLICT_TTL)
            .await
            .is_err()
        {
            drop(tokio::spawn(async move {
                if self
                    .transition_state(SkydiveCallState::Conflict, SKYDIVE_CONFLICT_TTL)
                    .await
                    .is_err()
                {
                    tracing::warn!("failed to apply skydive conflict cooldown");
                }
                self.clear_pending_index().await;
            }));
        } else {
            self.clear_pending_index().await;
        }
        Ok(())
    }

    async fn establish(mut self) -> Result<(), ProviderError> {
        let mut cleanup_failed = false;
        let owner = self.binding.owner.clone();
        let active = SkydiveCallState::Call {
            owner: owner.clone(),
            phase: SkydiveCallPhase::Active,
            feedback: BTreeMap::new(),
        };
        let promoted = self
            .transition_state(active, SKYDIVE_CALL_ACTIVE_TTL)
            .await
            .inspect_err(|_| {
                // 交接结果无法确认时保留有时限的反馈索引，挂断仍可找到预占账号
                self.indexed = false;
            })?;
        let SkydiveCallBinding {
            resources,
            account,
            client_key,
            ..
        } = self.binding.as_ref();
        // 挂断期间不改动占用，但成功的协商仍可为原通话登记入口
        if promoted || self.is_renegotiation() {
            match publish_call_owner(&self.binding, self.renegotiation_ingress.as_deref()).await {
                OwnerOutcome::Superseded if self.is_renegotiation() => {}
                OwnerOutcome::Installed => {}
                outcome @ (OwnerOutcome::Superseded | OwnerOutcome::Unverified) => {
                    remove_call_if_matches(
                        resources,
                        account.id(),
                        &crate::request_identity::oauth_identity_key(account),
                        client_key,
                        &owner,
                    )
                    .await?;
                    if matches!(outcome, OwnerOutcome::Unverified) {
                        self.clear_pending_index().await;
                        return Err(store_error(UpstreamSendState::Sent));
                    }
                }
                // 新归属已经确认，仍要续期序号及清理新通话的临时索引
                OwnerOutcome::CleanupFailed => cleanup_failed = true,
                OwnerOutcome::StoreFailed => {
                    // 已建连时保留有时限的反馈索引，禁止在不确定归属时重放首拨
                    self.indexed = false;
                    return Err(store_error(UpstreamSendState::Sent));
                }
            }
        } else if !matches!(
            is_generation_already_closed(
                resources,
                client_key,
                &owner.effective_session,
                owner.generation,
            )
            .await,
            Ok(true)
        ) {
            // 只有已完成的挂断允许首拨在预占消失后正常结束，不能交付失去占用的成功响应
            self.clear_pending_index().await;
            return Err(store_error(UpstreamSendState::Sent));
        }
        if promoted {
            dial_sequence(
                resources,
                client_key,
                DialSequence::Retain(owner.generation),
            )
            .await?;
        }
        self.clear_pending_index().await;
        if cleanup_failed {
            return Err(store_error(UpstreamSendState::Sent));
        }
        Ok(())
    }

    async fn rollback(&mut self) {
        self.stop_renewal();
        if self.rollback_on_drop {
            self.binding.rollback_pending().await;
            self.rollback_on_drop = false;
        }
        self.clear_pending_index().await;
    }
}

impl Drop for SkydiveCallReservation {
    fn drop(&mut self) {
        self.stop_renewal();
        let rollback = self.rollback_on_drop;
        let indexed = self.indexed;
        if (rollback || indexed)
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let binding = self.binding.clone();
            drop(handle.spawn(async move {
                if rollback {
                    binding.rollback_pending().await;
                }
                if indexed {
                    let _ = binding.update_pending_index(false).await;
                }
            }));
        }
    }
}

async fn try_claim_realtime_call(
    binding: SkydiveCallBinding,
    pre_lease_observed: Option<&Binding<SkydiveCallState>>,
    use_effective_session: bool,
) -> Result<ClaimOutcome, ProviderError> {
    let key = binding
        .resources
        .key(SKYDIVE_CALL_DOMAIN, binding.account.id().as_str())
        .map_err(|_| store_error(UpstreamSendState::NotSent))?;
    let mut reservation = Box::new(SkydiveCallReservation {
        binding: Box::new(binding),
        key,
        stop_renew: None,
        renegotiation_ingress: None,
        prior_session: None,
        indexed: false,
        rollback_on_drop: false,
    });
    let binding = &reservation.binding;
    let resources = &binding.resources;
    let account = &binding.account;
    let client_key = &binding.client_key;
    let match_session_hash = binding.owner.effective_session.as_str();
    let observed_active = pre_lease_observed
        .and_then(|binding| binding.active_call(account, client_key))
        .filter(|owner| !use_effective_session || owner.effective_session == match_session_hash);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let current = resources
            .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, account.id().as_str())
            .await
            .map_err(|_| store_error(UpstreamSendState::NotSent))?;
        // 入场时已确认的重协商始终属于原通话，后续预占不能把它变成跨账号首拨
        if observed_active.is_none()
            && let Some(existing) = &current
        {
            let blocked = existing.blocks(
                SkydiveEndpoint::RealtimeSd,
                account,
                client_key,
                match_session_hash,
                use_effective_session,
            );
            if blocked {
                return Ok(ClaimOutcome::OccupiedByOther);
            }
        }
        let current_active = current
            .as_ref()
            .and_then(|binding| binding.active_call(account, client_key));
        if let Some(active) = observed_active.or(current_active) {
            // 直传生效会话的重协商也要保留并续期建连时的入站别名
            reservation.renegotiation_ingress = Some(
                std::mem::replace(&mut reservation.binding.owner, active.clone()).ingress_session,
            );
            return Ok(ClaimOutcome::Claimed(reservation));
        }
        let prior_closing = current.as_ref().and_then(|existing| {
            if !existing.matches(account) || !existing.owned_by(client_key) {
                return None;
            }
            match &existing.record.data {
                SkydiveCallState::Call {
                    owner,
                    phase: SkydiveCallPhase::Active,
                    feedback,
                } if !feedback.is_empty() => Some(Box::new(SkydivePriorClosing {
                    owner: owner.clone(),
                    feedback: feedback.clone(),
                })),
                _ => None,
            }
        });
        let prior_session = prior_closing
            .as_ref()
            .map(|prior| prior.owner.effective_session.clone());
        let raw = resources
            .encode(
                account,
                client_key,
                SkydiveCallState::Call {
                    owner: binding.owner.clone(),
                    phase: SkydiveCallPhase::Pending {
                        confirmed: false,
                        prior: prior_closing
                            .map_or(SkydivePriorCall::None, SkydivePriorCall::Closing),
                    },
                    feedback: BTreeMap::new(),
                },
            )
            .map_err(|_| store_error(UpstreamSendState::NotSent))?;
        let update = match &current {
            None => ResourceUpdate::Create {
                value: &raw,
                ttl: SKYDIVE_CALL_PENDING_TTL,
            },
            Some(existing) => ResourceUpdate::ReplaceWithTtl {
                expected: &existing.raw,
                value: &raw,
                ttl: SKYDIVE_CALL_PENDING_TTL,
            },
        };
        // 存储执行写入后可能还没返回，等待回执时取消也要按本次 call_id 撤销
        reservation.rollback_on_drop = true;
        match resources.update(&reservation.key, update).await {
            Ok(true) => {}
            Ok(false) => {
                reservation.rollback_on_drop = false;
                continue;
            }
            Err(_) => {
                reservation.rollback().await;
                return Err(store_error(UpstreamSendState::NotSent));
            }
        }
        reservation.stop_renew = spawn_pending_renewal(
            resources.clone(),
            account.id().clone(),
            reservation.key.clone(),
            binding.owner.call_id.clone(),
            raw,
        );
        reservation.prior_session = prior_session;
        // 先登记入站归属，首拨等待 Attempt 时挂断也不能逃逸到备用账号
        reservation.indexed = true;
        if let Err(error) = reservation.binding.update_pending_index(true).await {
            reservation.rollback().await;
            return Err(error);
        }
        return Ok(ClaimOutcome::Claimed(reservation));
    }
    Err(provider_error(
        ProviderErrorKind::AccountCapacityUnavailable,
        UpstreamSendState::NotSent,
    )
    .with_retry_after(SKYDIVE_BUSY_RETRY_AFTER))
}

// 首拨返回时即使已进入 Closing，仍保留对应的反馈归属直到成功挂断
async fn is_established_call(
    resources: &ResourceBindings,
    account: &ProviderAccount,
    client_key: &ClientApiKeyId,
    call_id: &str,
) -> Result<bool, ProviderStoreError> {
    is_call_present_on_account(
        resources,
        account.id().as_str(),
        &crate::request_identity::oauth_identity_key(account),
        client_key,
        call_id,
    )
    .await
}

async fn is_active_call_on_account(
    resources: &ResourceBindings,
    account_id: &ProviderAccountId,
    identity: &str,
    client_key: &ClientApiKeyId,
    expected_call_id: &str,
) -> Result<bool, ProviderStoreError> {
    let current = resources
        .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, account_id.as_str())
        .await?;
    Ok(current.is_some_and(|binding| {
        binding.account == *account_id
            && binding.identity() == identity
            && binding.owned_by(client_key)
            && matches!(
                &binding.record.data,
                SkydiveCallState::Call {
                    owner,
                    phase: SkydiveCallPhase::Active,
                    feedback,
                } if feedback.is_empty() && owner.call_id == expected_call_id
            )
    }))
}

async fn is_call_present_on_account(
    resources: &ResourceBindings,
    account_id: &str,
    identity: &str,
    client_key: &ClientApiKeyId,
    expected_call_id: &str,
) -> Result<bool, ProviderStoreError> {
    let current = resources
        .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, account_id)
        .await?;
    Ok(current.is_some_and(|binding| {
        binding.account.as_str() == account_id
            && binding.identity() == identity
            && binding.owned_by(client_key)
            && binding
                .record
                .data
                .established_owner()
                .is_some_and(|owner| owner.call_id == expected_call_id)
    }))
}

enum OwnerOutcome {
    Installed,
    CleanupFailed,
    Superseded,
    Unverified,
    StoreFailed,
}

/// 首拨和重协商共用一次主归属发布，先完成的请求创建记录，后完成的按同一通话合并入口
async fn publish_call_owner(active: &SkydiveCallBinding, ingress: Option<&str>) -> OwnerOutcome {
    let SkydiveCallBinding {
        resources,
        account,
        client_key,
        owner,
        ttl,
    } = active;
    let effective_session_hash = owner.effective_session.as_str();
    let ttl = *ttl;
    if effective_session_hash.is_empty() {
        return OwnerOutcome::StoreFailed;
    }
    let Ok(key) = resources.key(SKYDIVE_CALL_OWNER_DOMAIN, effective_session_hash) else {
        return OwnerOutcome::StoreFailed;
    };
    // 写入前后必须同时确认通话未关闭且仍由本账号占用，读取失败不能作为任一条件的证明
    let verify = || async {
        if is_generation_already_closed(
            resources,
            client_key,
            effective_session_hash,
            owner.generation,
        )
        .await?
        {
            return Ok(false);
        }
        is_established_call(resources, account, client_key, &owner.call_id).await
    };
    for _ in 0..MAX_CAS_ATTEMPTS {
        let Ok(current) = resources
            .load::<SkydiveOwnerIndex>(SKYDIVE_CALL_OWNER_DOMAIN, effective_session_hash)
            .await
        else {
            return OwnerOutcome::StoreFailed;
        };
        let mut index = SkydiveOwnerIndex {
            owner: owner.clone(),
            extra_ingress: Vec::new(),
        };
        let mut same_call = false;
        if let Some(existing) = &current {
            if !existing.owned_by(client_key) {
                return OwnerOutcome::StoreFailed;
            }
            let previous = &existing.record.data;
            if previous.owner.supersedes(owner) {
                return OwnerOutcome::Superseded;
            }
            if previous.owner == *owner {
                if !existing.matches(account) {
                    return OwnerOutcome::StoreFailed;
                }
                same_call = true;
                index.extra_ingress.clone_from(&previous.extra_ingress);
            }
        }
        let added = ingress.filter(|session| {
            !session.is_empty()
                && *session != owner.ingress_session
                && *session != owner.effective_session
                && !index.extra_ingress.iter().any(|known| known == session)
                && index.extra_ingress.len() < MAX_INGRESS_ALIAS_ENTRIES
        });
        if let Some(session) = added {
            index.extra_ingress.push(session.to_owned());
        }
        let Ok(value) = resources.encode(account, client_key, &index) else {
            return OwnerOutcome::StoreFailed;
        };
        match verify().await {
            Ok(true) => {}
            Ok(false) => return OwnerOutcome::Superseded,
            Err(_) => return OwnerOutcome::StoreFailed,
        }
        let update = match &current {
            None => ResourceUpdate::Create { value: &value, ttl },
            Some(existing) if same_call && added.is_none() => ResourceUpdate::Touch {
                expected: &existing.raw,
                ttl,
            },
            Some(existing) => ResourceUpdate::ReplaceWithTtl {
                expected: &existing.raw,
                value: &value,
                ttl,
            },
        };
        let installed = match resources.update(&key, update).await {
            Ok(false) => continue,
            Ok(true) => true,
            // 更新同一通话时，按新版本重读重试即可，不涉及前任清理
            Err(_) if same_call => continue,
            Err(_) => {
                // 复核本次通话身份。回执等待期间若已被后继取代或挂断，仍需清理前任
                let mut observed = None;
                for _ in 0..MAX_CAS_ATTEMPTS {
                    if let Ok(record) = resources
                        .load::<SkydiveCallOwner>(SKYDIVE_CALL_OWNER_DOMAIN, effective_session_hash)
                        .await
                    {
                        observed = Some(record);
                        break;
                    }
                }
                match observed.flatten() {
                    Some(record)
                        if record.owned_by(client_key)
                            && record.matches(account)
                            && record.record.data == *owner =>
                    {
                        true
                    }
                    Some(record)
                        if record.owned_by(client_key) && record.record.data.supersedes(owner) =>
                    {
                        false
                    }
                    _ if matches!(
                        is_generation_already_closed(
                            resources,
                            client_key,
                            effective_session_hash,
                            owner.generation
                        )
                        .await,
                        Ok(true)
                    ) =>
                    {
                        false
                    }
                    _ => return OwnerOutcome::StoreFailed,
                }
            }
        };
        // 读取归属与写入之间可能已有更新的通话完成建连并挂断
        let verified = if installed { verify().await } else { Ok(false) };
        let outcome = if !installed {
            OwnerOutcome::Superseded
        } else if matches!(verified, Ok(true)) {
            let mut result = OwnerOutcome::Installed;
            for session in std::iter::once(&owner.ingress_session).chain(&index.extra_ingress) {
                if sync_ingress_call_alias(resources, session, account, client_key, owner, ttl)
                    .await
                {
                    continue;
                }
                // 首拨原入口已有临时索引，无法发布时由调用方保留。新入口单独登记，不覆盖原入口
                if (ingress.is_none() && session == &owner.ingress_session)
                    || update_pending_session(
                        resources, account, client_key, owner, ttl, session, true,
                    )
                    .await
                    .is_err()
                {
                    result = OwnerOutcome::StoreFailed;
                }
            }
            result
        } else {
            if same_call {
                // 续期后读失败不能撤销已确认的通话
                return if verified.is_err() {
                    OwnerOutcome::StoreFailed
                } else {
                    OwnerOutcome::Superseded
                };
            }
            // 仅撤销刚写入的版本，期间若有更新的通话接管则保留其归属
            let removed = resources
                .update(&key, ResourceUpdate::Remove { expected: &value })
                .await;
            if verified.is_err() || removed.is_err() {
                OwnerOutcome::Unverified
            } else {
                OwnerOutcome::Superseded
            }
        };
        // 主归属一旦被替换，只有写入方还持有前任快照，挂断先完成也必须清理它
        if let Some(previous) = current
            && release_superseded_call(active, &previous).await.is_err()
            && release_superseded_call(active, &previous).await.is_err()
        {
            let active = active.clone();
            drop(tokio::spawn(async move {
                if release_superseded_call(&active, &previous).await.is_err() {
                    tracing::warn!("failed to release superseded skydive call");
                }
            }));
            if matches!(outcome, OwnerOutcome::Installed) {
                return OwnerOutcome::CleanupFailed;
            }
        }
        return outcome;
    }
    OwnerOutcome::StoreFailed
}

/// 在独立 `skydive-call-ingress` 域维护 `ingress_session != effective_session` 的有界活跃入站列表，绝不触碰主归属域
async fn sync_ingress_call_alias(
    resources: &ResourceBindings,
    ingress_session: &str,
    account: &ProviderAccount,
    client_key: &ClientApiKeyId,
    owner: &SkydiveCallOwner,
    ttl: Duration,
) -> bool {
    if ingress_session.is_empty() || ingress_session == owner.effective_session {
        return true;
    }
    let Ok(key) = resources.key(SKYDIVE_CALL_INGRESS_DOMAIN, ingress_session) else {
        return true;
    };
    let new_entry = SkydiveIngressEntry {
        account: account.id().as_str().to_owned(),
        identity: crate::request_identity::oauth_identity_key(account),
        owner: owner.clone(),
    };
    for _ in 0..MAX_CAS_ATTEMPTS {
        let Ok(current) = resources
            .load::<SkydiveIngressAliases>(SKYDIVE_CALL_INGRESS_DOMAIN, ingress_session)
            .await
        else {
            continue;
        };
        match is_established_call(resources, account, client_key, &owner.call_id).await {
            Ok(true) => {}
            Ok(false) => return true,
            Err(_) => continue,
        }
        let mut next_entries = Vec::with_capacity(MAX_INGRESS_ALIAS_ENTRIES);
        if let Some(existing) = &current {
            if !existing.owned_by(client_key) {
                return true;
            }
            for item in &existing.record.data.entries {
                if item.owner.effective_session == owner.effective_session {
                    if item.owner.supersedes(owner) {
                        return true;
                    }
                    continue;
                }
                if !matches!(
                    is_call_present_on_account(
                        resources,
                        &item.account,
                        &item.identity,
                        client_key,
                        &item.owner.call_id,
                    )
                    .await,
                    Ok(false)
                ) {
                    next_entries.push(item.clone());
                }
            }
        }
        // 不完整的提示无法用来选号，只保存有时限的标记，避免后续挂断或新增误恢复唯一归属
        let incomplete = next_entries.len() >= MAX_INGRESS_ALIAS_ENTRIES
            || current
                .as_ref()
                .is_some_and(|existing| existing.record.data.incomplete);
        if incomplete {
            next_entries.clear();
        } else {
            next_entries.push(new_entry.clone());
        }
        let Ok(value) = resources.encode(
            account,
            client_key,
            SkydiveIngressAliases {
                entries: next_entries,
                incomplete,
            },
        ) else {
            return true;
        };
        let update = match &current {
            None => ResourceUpdate::Create { value: &value, ttl },
            Some(existing) => ResourceUpdate::ReplaceWithTtl {
                expected: &existing.raw,
                value: &value,
                ttl,
            },
        };
        match resources.update(&key, update).await {
            Ok(true) => {
                if matches!(
                    is_established_call(resources, account, client_key, &owner.call_id).await,
                    Ok(false)
                ) {
                    let _ = remove_matching_ingress_alias_by_call_id(
                        resources,
                        ingress_session,
                        account,
                        client_key,
                        &owner.call_id,
                        ttl,
                    )
                    .await;
                }
                return true;
            }
            Ok(false) | Err(_) => continue,
        }
    }
    false
}

async fn remove_matching_ingress_alias_by_call_id(
    resources: &ResourceBindings,
    ingress_session: &str,
    account: &ProviderAccount,
    client_key: &ClientApiKeyId,
    target_call_id: &str,
    ttl: Duration,
) -> Result<(), ProviderError> {
    let failure = || store_error(UpstreamSendState::Sent);
    if ingress_session.is_empty() {
        return Ok(());
    }
    for _ in 0..MAX_CAS_ATTEMPTS {
        let Some(current) = resources
            .load::<SkydiveIngressAliases>(SKYDIVE_CALL_INGRESS_DOMAIN, ingress_session)
            .await
            .map_err(|_| failure())?
        else {
            return Ok(());
        };
        if !current.owned_by(client_key) {
            return Ok(());
        }
        let mut retained = Vec::with_capacity(current.record.data.entries.len());
        let mut changed = false;
        for entry in &current.record.data.entries {
            if entry.owner.call_id == target_call_id {
                changed = true;
                continue;
            }
            if matches!(
                is_call_present_on_account(
                    resources,
                    &entry.account,
                    &entry.identity,
                    client_key,
                    &entry.owner.call_id,
                )
                .await,
                Ok(false)
            ) {
                changed = true;
                continue;
            }
            retained.push(entry.clone());
        }
        if !changed {
            return Ok(());
        }
        let value;
        let update = if retained.is_empty() && !current.record.data.incomplete {
            ResourceUpdate::Remove {
                expected: &current.raw,
            }
        } else {
            value = resources
                .encode(
                    account,
                    client_key,
                    SkydiveIngressAliases {
                        entries: retained,
                        incomplete: current.record.data.incomplete,
                    },
                )
                .map_err(|_| failure())?;
            ResourceUpdate::ReplaceWithTtl {
                expected: &current.raw,
                value: &value,
                ttl,
            }
        };
        if resources
            .update(&current.key, update)
            .await
            .map_err(|_| failure())?
        {
            return Ok(());
        }
    }
    Err(failure())
}

async fn remove_call_if_matches(
    resources: &ResourceBindings,
    account: &ProviderAccountId,
    identity: &str,
    client_key: &ClientApiKeyId,
    target: &SkydiveCallOwner,
) -> Result<bool, ProviderError> {
    let failure = || store_error(UpstreamSendState::Sent);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut current = match resources
            .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, account.as_str())
            .await
        {
            Ok(Some(current)) => current,
            // 上一次释放可能已成功移除占用，重试时仍要按原 call_id 清理临时索引
            Ok(None) => return Ok(true),
            Err(_) => continue,
        };
        if current.account != *account
            || current.identity() != identity
            || !current.owned_by(client_key)
        {
            return Ok(false);
        }
        let replacement;
        let update = match &mut current.record.data {
            SkydiveCallState::Call {
                owner,
                phase:
                    SkydiveCallPhase::Active
                    | SkydiveCallPhase::Pending {
                        confirmed: true, ..
                    },
                ..
            } if owner == target => ResourceUpdate::Remove {
                expected: &current.raw,
            },
            // 挂断或换号时原通话可能被重拨临时覆盖，只撤销旧占用，不改变新预占的剩余寿命
            SkydiveCallState::Call {
                phase: SkydiveCallPhase::Pending { prior, .. },
                ..
            } if matches!(&*prior, SkydivePriorCall::Closing(old) if &old.owner == target) => {
                *prior = SkydivePriorCall::None;
                replacement = current.encode_replacement().map_err(|_| failure())?;
                ResourceUpdate::Replace {
                    expected: &current.raw,
                    value: &replacement,
                }
            }
            _ => return Ok(false),
        };
        if matches!(resources.update(&current.key, update).await, Ok(true)) {
            return Ok(true);
        }
    }
    Err(failure())
}

/// 同一生效会话在允许换号的亲和策略下切到新账号建立通话后，按捕获的 `call_id` 与代数清理被取代的旧活跃占用及旧入站别名
async fn release_superseded_call(
    active: &SkydiveCallBinding,
    previous_owner: &Binding<SkydiveOwnerIndex>,
) -> Result<(), ProviderError> {
    let SkydiveCallBinding {
        resources,
        account,
        client_key,
        owner,
        ttl,
    } = active;
    let previous = &previous_owner.record.data;
    if !previous_owner.owned_by(client_key)
        || previous.owner.effective_session != owner.effective_session
        || previous.owner.generation >= owner.generation
    {
        return Ok(());
    }
    let superseded_call_id = previous.owner.call_id.as_str();
    if previous_owner.account != *account.id() {
        remove_call_if_matches(
            resources,
            &previous_owner.account,
            previous_owner.identity(),
            client_key,
            &previous.owner,
        )
        .await?;
    }
    for old_ingress in
        std::iter::once(&previous.owner.ingress_session).chain(&previous.extra_ingress)
    {
        if old_ingress != &previous.owner.ingress_session {
            update_pending_session(
                resources,
                account,
                client_key,
                &previous.owner,
                *ttl,
                old_ingress,
                false,
            )
            .await
            .map_err(|_| store_error(UpstreamSendState::Sent))?;
        }
        if *old_ingress != previous.owner.effective_session && *old_ingress != owner.ingress_session
        {
            remove_matching_ingress_alias_by_call_id(
                resources,
                old_ingress,
                account,
                client_key,
                superseded_call_id,
                *ttl,
            )
            .await?;
        }
    }
    Ok(())
}

async fn remove_matching_owner_by_call_id(
    resources: &ResourceBindings,
    client_key: &ClientApiKeyId,
    source: &PinnedCallSource,
    account: &ProviderAccount,
    ttl: Duration,
) -> Result<(), ProviderError> {
    let effective_session_hash = &source.owner.effective_session;
    if effective_session_hash.is_empty() {
        return Ok(());
    }
    let failure = || store_error(UpstreamSendState::Sent);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let current = resources
            .load::<SkydiveOwnerIndex>(SKYDIVE_CALL_OWNER_DOMAIN, effective_session_hash)
            .await
            .map_err(|_| failure())?;
        let Some(current) = current.filter(|binding| {
            binding.owned_by(client_key)
                && binding.account == source.account
                && binding.identity() == source.identity
                && binding.record.data.owner.call_id == source.owner.call_id
        }) else {
            return Ok(());
        };
        // 先清入口再按版本删除主归属，保留清理失败时重试所需的反向索引
        for ingress in &current.record.data.extra_ingress {
            update_pending_session(
                resources,
                account,
                client_key,
                &source.owner,
                ttl,
                ingress,
                false,
            )
            .await
            .map_err(|_| failure())?;
            remove_matching_ingress_alias_by_call_id(
                resources,
                ingress,
                account,
                client_key,
                &source.owner.call_id,
                ttl,
            )
            .await?;
        }
        if resources
            .update(
                &current.key,
                ResourceUpdate::Remove {
                    expected: &current.raw,
                },
            )
            .await
            .map_err(|_| failure())?
        {
            return Ok(());
        }
    }
    Err(failure())
}

// 捕获的通话决定反馈的投递账号，清理范围由最终会话和挂断入场序号决定
#[derive(Clone)]
struct SkydiveFeedbackTarget {
    id: String,
    sending_account: Option<ProviderAccount>,
    resources: ResourceBindings,
    client_key: ClientApiKeyId,
    session: String,
    cutoff: u64,
    ttl: Duration,
    captured: Option<PinnedCallSource>,
}

impl SkydiveFeedbackTarget {
    async fn update_closure(
        &self,
        account: &ProviderAccount,
        action: CloseAction,
    ) -> Result<(), ProviderError> {
        let failure = || {
            store_error(if matches!(action, CloseAction::Complete) {
                UpstreamSendState::Sent
            } else {
                UpstreamSendState::NotSent
            })
        };
        let key = self
            .resources
            .key(SKYDIVE_CALL_SEQ_DOMAIN, &self.session)
            .map_err(|_| failure())?;
        for _ in 0..MAX_CAS_ATTEMPTS {
            let current = self
                .resources
                .load::<SkydiveCloseState>(SKYDIVE_CALL_SEQ_DOMAIN, &self.session)
                .await
                .map_err(|_| failure())?;
            let (expected, mut state) = match current {
                Some(record) if record.owned_by(&self.client_key) => {
                    (Some(record.raw), record.record.data)
                }
                Some(_) => return Err(failure()),
                None => (None, SkydiveCloseState::default()),
            };
            match action {
                CloseAction::Sending => {
                    state.sending.insert(self.id.clone(), self.cutoff);
                }
                CloseAction::Cancel => {
                    if state.sending.remove(&self.id).is_none() {
                        return Ok(());
                    }
                }
                CloseAction::Complete => {
                    if state.sending.remove(&self.id).is_none() && state.through >= self.cutoff {
                        return Ok(());
                    }
                    state.through = state.through.max(self.cutoff);
                }
            }
            let value = self
                .resources
                .encode(account, &self.client_key, state)
                .map_err(|_| failure())?;
            let ttl = self.ttl;
            let update = match &expected {
                Some(expected) => ResourceUpdate::ReplaceWithTtl {
                    expected,
                    value: &value,
                    ttl,
                },
                None => ResourceUpdate::Create { value: &value, ttl },
            };
            if self
                .resources
                .update(&key, update)
                .await
                .map_err(|_| failure())?
            {
                return Ok(());
            }
        }
        Err(failure())
    }

    async fn rollback(&self) -> Result<(), ProviderError> {
        if let Some(account) = &self.sending_account {
            self.update_closure(account, CloseAction::Cancel).await?;
        }
        self.update_feedback(false).await.map(|_| ())
    }

    async fn update_feedback(&self, register: bool) -> Result<bool, ProviderError> {
        let Some(source) = &self.captured else {
            return Ok(false);
        };
        let captured = &source.owner;
        let failure = || store_error(UpstreamSendState::NotSent);
        for _ in 0..MAX_CAS_ATTEMPTS {
            // 撤销按标记幂等，短暂读写故障与 CAS 冲突共用重试上限
            let mut current = match self
                .resources
                .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, source.account.as_str())
                .await
            {
                Ok(Some(current)) => current,
                Ok(None) => return Ok(false),
                Err(_) if !register => continue,
                Err(_) => return Err(failure()),
            };
            if !current.owned_by(&self.client_key)
                || current.account != source.account
                || current.identity() != source.identity
            {
                return Ok(false);
            }
            let SkydiveCallState::Call {
                owner,
                phase,
                feedback,
            } = &mut current.record.data
            else {
                return Ok(false);
            };
            let ttl = match phase {
                SkydiveCallPhase::Pending { .. } => SKYDIVE_CALL_PENDING_TTL,
                SkydiveCallPhase::Active => SKYDIVE_CALL_ACTIVE_TTL,
            };
            let provisional = matches!(
                phase,
                SkydiveCallPhase::Pending {
                    confirmed: false,
                    ..
                }
            );
            let markers = if owner == captured || (provisional && owner.call_id == captured.call_id)
            {
                feedback
            } else if let SkydiveCallPhase::Pending {
                prior: SkydivePriorCall::Closing(prior),
                ..
            } = phase
                && &prior.owner == captured
            {
                &mut prior.feedback
            } else {
                return Ok(false);
            };
            if register {
                markers.insert(self.id.clone(), self.session.clone());
            } else if markers.remove(&self.id).is_none() {
                return Ok(false);
            }
            let value = current.encode_replacement().map_err(|_| failure())?;
            match self
                .resources
                .update(
                    &current.key,
                    ResourceUpdate::ReplaceWithTtl {
                        expected: &current.raw,
                        value: &value,
                        ttl,
                    },
                )
                .await
            {
                Ok(true) => return Ok(true),
                Err(_) if register => return Err(failure()),
                Ok(false) | Err(_) => {}
            }
        }
        Err(failure())
    }

    async fn release_call(
        &self,
        account: &ProviderAccount,
        source: PinnedCallSource,
    ) -> Result<(), ProviderError> {
        let released = remove_call_if_matches(
            &self.resources,
            &source.account,
            &source.identity,
            &self.client_key,
            &source.owner,
        )
        .await?;
        remove_matching_owner_by_call_id(
            &self.resources,
            &self.client_key,
            &source,
            account,
            self.ttl,
        )
        .await?;
        let owner = source.owner;
        if owner.ingress_session != owner.effective_session {
            remove_matching_ingress_alias_by_call_id(
                &self.resources,
                &owner.ingress_session,
                account,
                &self.client_key,
                &owner.call_id,
                self.ttl,
            )
            .await?;
        }
        // 未确认的首拨仍可能改写到其他会话，确认占用已释放后才清除其临时索引
        if released {
            SkydiveCallBinding {
                resources: self.resources.clone(),
                account: account.clone(),
                client_key: self.client_key.clone(),
                ttl: self.ttl,
                owner,
            }
            .update_pending_index(false)
            .await
            .map_err(|_| store_error(UpstreamSendState::Sent))?;
        }
        Ok(())
    }

    async fn release(&self, account: &ProviderAccount) -> Result<(), ProviderError> {
        // 先写挂断记录，再查挂断期间出现的占用，与首拨写入归属后的复核配对
        self.update_closure(account, CloseAction::Complete).await?;
        if let Some(source) = &self.captured {
            self.release_call(account, source.clone()).await?;
        }
        // 换号期间在途首拨与正式归属可能分属不同账号，两者均按本次关闭范围复核
        let failure = |_| store_error(UpstreamSendState::Sent);
        let pending = self
            .resources
            .load::<SkydiveIngressAliases>(
                SKYDIVE_CALL_INGRESS_DOMAIN,
                &format!("pending:{}", self.session),
            )
            .await
            .map_err(failure)?;
        if let Some(index) = pending.filter(|index| index.owned_by(&self.client_key)) {
            for entry in index.record.data.entries {
                if entry.owner.generation <= self.cutoff
                    && let Some((source, _)) = entry
                        .pending_source(&self.resources, &self.client_key)
                        .await
                        .map_err(|_| store_error(UpstreamSendState::Sent))?
                    && source.owner.effective_session == self.session
                {
                    self.release_call(account, source).await?;
                }
            }
        }
        if let Some(binding) = self
            .resources
            .load::<SkydiveCallOwner>(SKYDIVE_CALL_OWNER_DOMAIN, &self.session)
            .await
            .map_err(failure)?
            && binding.owned_by(&self.client_key)
            && binding.record.data.generation <= self.cutoff
        {
            self.release_call(account, PinnedCallSource::from(binding))
                .await?;
        }
        dial_sequence(
            &self.resources,
            &self.client_key,
            DialSequence::Retain(self.cutoff),
        )
        .await?;
        Ok(())
    }
}

// 上游结果决定取消时应补做的本地操作。收到成功响应后绝不能只撤销反馈标记
enum SkydiveFeedbackCleanup {
    Rollback,
    Release(Arc<ProviderAccount>),
}

struct SkydiveFeedbackRelease {
    target: Arc<SkydiveFeedbackTarget>,
    cleanup: Option<SkydiveFeedbackCleanup>,
}

impl SkydiveFeedbackRelease {
    // 从首次捕获通话起直至收到上游结果，租约等待、换号和中间件共用一份可撤销的关闭意图
    async fn prepare(
        resources: &ResourceBindings,
        context: &AttemptContext,
        session: &str,
        cutoff: u64,
        captured: Option<&PinnedCallSource>,
    ) -> Result<Self, ProviderError> {
        let target = Arc::new(SkydiveFeedbackTarget {
            id: Uuid::new_v4().to_string(),
            sending_account: None,
            resources: resources.clone(),
            client_key: context.client_api_key_ref().clone(),
            session: session.to_owned(),
            cutoff,
            captured: captured.cloned(),
            ttl: context
                .account_selection_policy()
                .session_affinity_ttl()
                .max(SKYDIVE_CALL_ACTIVE_TTL),
        });
        let cleanup = captured.map(|_| SkydiveFeedbackCleanup::Rollback);
        let mut release = Self { target, cleanup };
        if captured.is_some() && !release.target.update_feedback(true).await? {
            release.cleanup = None;
        }
        Ok(release)
    }

    // 出站中间件返回后统一复核入场范围内的最新归属，已准备的请求不能借用另一账号的凭据
    async fn verify_before_send(
        &mut self,
        provider: &CodexProvider,
        account: &ProviderAccount,
    ) -> Result<(), ProviderError> {
        let target = Arc::make_mut(&mut self.target);
        // 最新协商尚未确定投递账号时，先登记范围再重读。首拨在发包前做相反顺序的核对
        if target.cutoff > 0
            && target
                .captured
                .as_ref()
                .is_none_or(|pin| pin.owner.generation < target.cutoff)
        {
            target.sending_account = Some(account.clone());
            self.cleanup = Some(SkydiveFeedbackCleanup::Rollback);
            target.update_closure(account, CloseAction::Sending).await?;
        }
        let source = provider
            .effective_call_source(
                &target.client_key,
                &target.session,
                SkydiveEndpoint::FeedbackComplete,
                Some(target.cutoff),
            )
            .await?;
        if source.as_ref().is_some_and(|owner| !owner.matches(account)) {
            return Err(unavailable_before_send());
        }
        if target.captured.is_some() {
            return Ok(());
        }
        // 尚无挂断标记时还要排除其他会话和晚于本次挂断的首拨
        let current = target
            .resources
            .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, account.id().as_str())
            .await
            .map_err(|_| store_error(UpstreamSendState::NotSent))?;
        if let Some(binding) = current
            && binding.matches(account)
            && (binding.blocks(
                SkydiveEndpoint::FeedbackComplete,
                account,
                &target.client_key,
                &target.session,
                true,
            ) || matches!(binding.record.data,
                    SkydiveCallState::Call { owner, .. } if owner.generation > target.cutoff))
        {
            return Err(unavailable_before_send());
        }
        if let Some(source) = source {
            target.captured = Some(source);
            self.cleanup = Some(SkydiveFeedbackCleanup::Rollback);
            target.update_feedback(true).await?;
        }
        Ok(())
    }

    async fn rollback(&mut self) {
        if matches!(self.cleanup, Some(SkydiveFeedbackCleanup::Rollback))
            && self.target.rollback().await.is_ok()
        {
            self.cleanup = None;
        }
    }

    async fn release(mut self, account: ProviderAccount) -> Result<(), ProviderError> {
        if self.target.cutoff == 0 {
            return Ok(());
        }
        // 只重试同一关闭范围的本地释放，连续失败则由 Drop 最后补做一次
        let account = Arc::new(account);
        self.cleanup = Some(SkydiveFeedbackCleanup::Release(Arc::clone(&account)));
        if self.target.release(&account).await.is_err() {
            self.target.release(&account).await?;
        }
        self.cleanup = None;
        Ok(())
    }
}

impl Drop for SkydiveFeedbackRelease {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let target = Arc::clone(&self.target);
            drop(handle.spawn(async move {
                let result = match cleanup {
                    SkydiveFeedbackCleanup::Rollback => target.rollback().await,
                    SkydiveFeedbackCleanup::Release(account) => target.release(&account).await,
                };
                if result.is_err() {
                    tracing::warn!("failed to complete skydive feedback cleanup");
                }
            }));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkydiveSelection {
    Ingress,
    TryIngressOwner,
    Effective,
    TryOwner,
}

struct SkydiveRoute {
    selected: SelectedSkydiveLease,
    pinned: Option<PinnedCallSource>,
    feedback_release: Option<SkydiveFeedbackRelease>,
    effective_session: Option<String>,
}

struct SelectedSkydiveLease {
    lease: CodexCredentialLease,
    reservation: Option<SkydiveCallReservation>,
    observed_call: Option<Binding<SkydiveCallState>>,
    bind_session_affinity: bool,
}

impl CodexProvider {
    fn skydive_target_url(&self, endpoint: SkydiveEndpoint) -> Result<Url, ProviderError> {
        let invalid = || provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent);
        match endpoint {
            SkydiveEndpoint::RealtimeSd => self
                .client
                .root_endpoint_origin(SKYDIVE_REALTIME_SD_PATH)
                .ok_or_else(invalid),
            SkydiveEndpoint::FeedbackComplete => self
                .client
                .endpoint_origin(SKYDIVE_FEEDBACK_COMPLETE_PATH)
                .map_err(|_| invalid()),
            SkydiveEndpoint::TboPrimary => self
                .client
                .endpoint_origin(SKYDIVE_TBO_PRIMARY_PATH)
                .map_err(|_| invalid()),
            SkydiveEndpoint::WhamUsage => self
                .client
                .endpoint_origin(SKYDIVE_WHAM_USAGE_PATH)
                .map_err(|_| invalid()),
            SkydiveEndpoint::AbInitialize => {
                Url::parse(SKYDIVE_STATSIG_INITIALIZE_URL).map_err(|_| invalid())
            }
        }
    }

    // 挂断在选号前统一截取入场时的通话范围，后发协商不能改变原账号或造成入口歧义
    async fn call_aliases(
        &self,
        client_key: &ClientApiKeyId,
        index: &str,
        feedback_cutoff: Option<u64>,
    ) -> Result<SkydiveIngressAliases, ProviderError> {
        let mut aliases = self
            .resources
            .load::<SkydiveIngressAliases>(SKYDIVE_CALL_INGRESS_DOMAIN, index)
            .await
            .map_err(|_| store_error(UpstreamSendState::NotSent))?
            .filter(|binding| binding.owned_by(client_key))
            .map(|binding| binding.record.data)
            .unwrap_or_default();
        if let Some(cutoff) = feedback_cutoff {
            aliases
                .entries
                .retain(|entry| entry.owner.generation <= cutoff);
        }
        Ok(aliases)
    }

    // 先读预占，再读正式归属，避免首拨在两次读取之间建连并清理临时索引
    async fn pending_feedback_index(
        &self,
        client_key: &ClientApiKeyId,
        session: &str,
        feedback_cutoff: Option<u64>,
    ) -> Result<Vec<SkydiveIngressEntry>, ProviderError> {
        if feedback_cutoff.is_none() {
            return Ok(Vec::new());
        }
        Ok(self
            .call_aliases(client_key, &format!("pending:{session}"), feedback_cutoff)
            .await?
            .entries)
    }

    // 只有同一生效会话的代数可以比较，共享入站需等 Attempt 确认生效会话
    async fn resolve_feedback_source(
        &self,
        client_key: &ClientApiKeyId,
        pending: Vec<SkydiveIngressEntry>,
        effective_session: Option<&str>,
        mut candidate: Option<PinnedCallSource>,
    ) -> Result<(Option<PinnedCallSource>, bool), ProviderError> {
        for entry in pending {
            let Some((source, _)) = entry.pending_source(&self.resources, client_key).await? else {
                continue;
            };
            if effective_session.is_some_and(|session| source.owner.effective_session != session) {
                continue;
            }
            if let Some(known) = &candidate {
                if known.owner.effective_session != source.owner.effective_session {
                    return Ok((None, true));
                }
                if known.owner.generation >= source.owner.generation {
                    continue;
                }
            }
            candidate = Some(source);
        }
        Ok((candidate, false))
    }

    async fn session_call_owner(
        &self,
        client_key: &ClientApiKeyId,
        session: &str,
        endpoint: SkydiveEndpoint,
        feedback_cutoff: Option<u64>,
    ) -> Result<Option<PinnedCallSource>, ProviderError> {
        let Some(owner) = self
            .resources
            .load::<SkydiveCallOwner>(SKYDIVE_CALL_OWNER_DOMAIN, session)
            .await
            .map_err(|_| store_error(UpstreamSendState::NotSent))?
            .filter(|binding| {
                binding.owned_by(client_key)
                    && feedback_cutoff.is_none_or(|cutoff| binding.record.data.generation <= cutoff)
            })
        else {
            return Ok(None);
        };
        // 挂断仍可撤销，配套请求按通话是否存在选号，只有 SDP 需要确认仍可重协商
        let present = match endpoint {
            SkydiveEndpoint::FeedbackComplete => Ok(true),
            SkydiveEndpoint::RealtimeSd => {
                is_active_call_on_account(
                    &self.resources,
                    &owner.account,
                    owner.identity(),
                    client_key,
                    &owner.record.data.call_id,
                )
                .await
            }
            SkydiveEndpoint::TboPrimary
            | SkydiveEndpoint::WhamUsage
            | SkydiveEndpoint::AbInitialize => {
                is_call_present_on_account(
                    &self.resources,
                    owner.account.as_str(),
                    owner.identity(),
                    client_key,
                    &owner.record.data.call_id,
                )
                .await
            }
        }
        .map_err(|_| store_error(UpstreamSendState::NotSent))?;
        if !present {
            return Ok(None);
        }
        Ok(Some(PinnedCallSource::from(owner)))
    }

    // 别名只指示要查询的会话，和中间件实际改写后的请求共用同一套归属判定
    async fn effective_call_source(
        &self,
        client_key: &ClientApiKeyId,
        session: &str,
        endpoint: SkydiveEndpoint,
        feedback_cutoff: Option<u64>,
    ) -> Result<Option<PinnedCallSource>, ProviderError> {
        let pending = self
            .pending_feedback_index(client_key, session, feedback_cutoff)
            .await?;
        let owner = self
            .session_call_owner(client_key, session, endpoint, feedback_cutoff)
            .await?;
        let (source, _) = self
            .resolve_feedback_source(client_key, pending, Some(session), owner)
            .await?;
        Ok(source)
    }

    async fn resolve_ingress_call_source(
        &self,
        client_key: &ClientApiKeyId,
        initial_session_hash: &str,
        endpoint: SkydiveEndpoint,
        feedback_cutoff: Option<u64>,
    ) -> Result<(Option<PinnedCallSource>, bool), ProviderError> {
        let pending = self
            .pending_feedback_index(client_key, initial_session_hash, feedback_cutoff)
            .await?;
        let direct_owner = self
            .session_call_owner(client_key, initial_session_hash, endpoint, feedback_cutoff)
            .await?;
        let mut aliases = self
            .call_aliases(client_key, initial_session_hash, feedback_cutoff)
            .await?;
        if aliases.incomplete {
            return Ok((None, true));
        }
        // 临时索引中的额外入口也按正式归属查找。普通未建连的首拨仍只有挂断可以捕获
        if feedback_cutoff.is_none() && direct_owner.is_none() && aliases.entries.is_empty() {
            let temporary = self
                .call_aliases(client_key, &format!("pending:{initial_session_hash}"), None)
                .await?;
            aliases
                .entries
                .extend(temporary.entries.into_iter().filter(|entry| {
                    entry.owner.effective_session != initial_session_hash
                        && entry.owner.ingress_session != initial_session_hash
                }));
        }
        let candidate = match aliases.entries.as_slice() {
            [] => direct_owner,
            [entry] if direct_owner.is_none() => {
                self.effective_call_source(
                    client_key,
                    &entry.owner.effective_session,
                    endpoint,
                    feedback_cutoff,
                )
                .await?
            }
            _ => return Ok((None, true)),
        };
        self.resolve_feedback_source(client_key, pending, None, candidate)
            .await
    }

    #[expect(clippy::too_many_arguments)]
    async fn select_and_claim_skydive(
        &self,
        context: &AttemptContext,
        endpoint: SkydiveEndpoint,
        response_origin: &Url,
        mut session_affinity: Option<&CodexSessionAffinity>,
        ingress_session_hash: &str,
        match_session_hash: &str,
        mut pinned_source: Option<&PinnedCallSource>,
        dial_generation: u64,
        selection: SkydiveSelection,
    ) -> Result<SelectedSkydiveLease, ProviderError> {
        let use_effective_session = matches!(
            selection,
            SkydiveSelection::Effective | SkydiveSelection::TryOwner
        );
        let diagnostic = context.is_diagnostic_required_account();
        let occupied_by_other = Mutex::new(BTreeMap::new());
        let mut bind_session_affinity = true;
        let mut defer_to_attempt = false;
        let observed_calls: Mutex<BTreeMap<ProviderAccountId, Option<Binding<SkydiveCallState>>>> =
            Mutex::new(BTreeMap::new());
        let (lease, reservation) = loop {
            // 新入站别名也要按它指向的生效会话核对占用，回退到普通选号时恢复入站身份
            let match_session_hash = pinned_source.map_or(match_session_hash, |pin| {
                pin.owner.effective_session.as_str()
            });
            let pinned_account = pinned_source.map(|source| &source.account);
            let try_ingress_owner =
                selection == SkydiveSelection::TryIngressOwner && pinned_account.is_some();
            let pre_lease = |account: ProviderAccount| -> BoxFuture<
                '_,
                Result<bool, CredentialSelectionError>,
            > {
                let resources = self.resources.clone();
                let client_key = context.client_api_key_ref().clone();
                let session_hash = match_session_hash.to_owned();
                let occupied_ref = &occupied_by_other;
                let observed_ref = &observed_calls;
                Box::pin(async move {
                    if let Some(pinned) = pinned_source
                        && !pinned.matches(&account)
                    {
                        return Err(CredentialSelectionError::NoEligibleCredential);
                    }
                    let current = resources
                        .load::<SkydiveCallState>(SKYDIVE_CALL_DOMAIN, account.id().as_str())
                        .await
                        .map_err(CredentialSelectionError::Coordinator)?;
                    let skip_foreign_block_for_pinned_feedback =
                        endpoint == SkydiveEndpoint::FeedbackComplete && pinned_source.is_some();
                    // 试探租约只向命中 Attempt 的同 Key 通话开放，其他 Key 和冲突冷却始终在租约前排除
                    let can_rewrite = |binding: &Binding<SkydiveCallState>| {
                        let SkydiveCallState::Call { phase, feedback, .. } = &binding.record.data else {
                            return false;
                        };
                        !use_effective_session
                            && binding.matches(&account)
                            && binding.owned_by(&client_key)
                            && (endpoint == SkydiveEndpoint::FeedbackComplete
                                || (endpoint == SkydiveEndpoint::RealtimeSd
                                    && *phase == SkydiveCallPhase::Active && feedback.is_empty()))
                            && context.matches_attempt_middleware(
                                OperationKind::ProviderHttp,
                                account.provider(),
                                None,
                                account.id(),
                            )
                    };
                    if defer_to_attempt {
                        if !current.as_ref().is_some_and(can_rewrite) {
                            return Ok(false);
                        }
                    } else if !skip_foreign_block_for_pinned_feedback
                        && let Some(binding) = &current
                    {
                        let blocked = binding.blocks(endpoint, &account, &client_key, &session_hash, use_effective_session);
                        if blocked {
                            occupied_ref
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .insert(account.id().clone(), can_rewrite(binding));
                            return Ok(false);
                        }
                    }
                    observed_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(account.id().clone(), current);
                    Ok(true)
                })
            };
            let pre_lease_hook: Option<PreLeaseAccountCheck<'_>> =
                (!diagnostic && bind_session_affinity).then_some(&pre_lease);
            let selected = self
                .selector
                .select_for_provider_endpoint(&SelectCodexProviderEndpointCredential {
                    request_url: response_origin,
                    attempt: context,
                    session_affinity: session_affinity
                        .filter(|_| bind_session_affinity && !defer_to_attempt),
                    model: CodexSelectionModel::Media(None, pinned_account, MediaAccess::PaidOAuth),
                    pre_lease_check: pre_lease_hook,
                    wait_for_capacity: !try_ingress_owner
                        && selection != SkydiveSelection::TryOwner,
                })
                .await;
            let lease = match selected {
                Ok(lease) => lease,
                Err(error) => {
                    // 入站提示无法立即准入时，不能又被同一入口的严格亲和挡在 Attempt 之前
                    if try_ingress_owner && exhausted_after_skydive_exclusion(&error).is_some() {
                        pinned_source = None;
                        session_affinity = None;
                        continue;
                    }
                    // 已持有可回退的租约时只尝试归属账号，既不入队也不重复领取原租约
                    if selection == SkydiveSelection::TryOwner
                        && exhausted_after_skydive_exclusion(&error).is_some()
                    {
                        return Err(provider_error(
                            ProviderErrorKind::AccountCapacityUnavailable,
                            UpstreamSendState::NotSent,
                        ));
                    }
                    if endpoint != SkydiveEndpoint::FeedbackComplete
                        && pinned_source.is_some()
                        && exhausted_after_skydive_exclusion(&error).is_some()
                    {
                        pinned_source = None;
                        continue;
                    }
                    let (has_occupied, may_rewrite) = {
                        let blocked = occupied_by_other
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        (
                            !blocked.is_empty(),
                            blocked.values().any(|&can_rewrite| can_rewrite),
                        )
                    };
                    // 先用正常候选，耗尽后才允许中间件解析会话，不为试探的入站会话写入亲和
                    if may_rewrite
                        && !defer_to_attempt
                        && exhausted_after_skydive_exclusion(&error).is_some()
                    {
                        defer_to_attempt = true;
                        continue;
                    }
                    if matches!(
                        endpoint,
                        SkydiveEndpoint::RealtimeSd | SkydiveEndpoint::FeedbackComplete
                    ) && has_occupied
                        && let Some(selector_retry) = exhausted_after_skydive_exclusion(&error)
                    {
                        let retry_after =
                            selector_retry.map_or(SKYDIVE_BUSY_RETRY_AFTER, |delay| {
                                delay
                                    .min(SKYDIVE_BUSY_RETRY_AFTER)
                                    .max(Duration::from_secs(1))
                            });
                        return Err(provider_error(
                            ProviderErrorKind::AccountCapacityUnavailable,
                            UpstreamSendState::NotSent,
                        )
                        .with_retry_after(retry_after));
                    }
                    // 预检与只读查询优先绑定空闲账号；全池空闲候选耗尽但有健康账号在通话中时允许临时借号一次
                    if matches!(
                        endpoint,
                        SkydiveEndpoint::TboPrimary
                            | SkydiveEndpoint::WhamUsage
                            | SkydiveEndpoint::AbInitialize
                    ) && bind_session_affinity
                        && has_occupied
                        && exhausted_after_skydive_exclusion(&error).is_some()
                    {
                        occupied_by_other
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clear();
                        bind_session_affinity = false;
                        continue;
                    }
                    return Err(map_selection_error(error));
                }
            };
            if lease.authentication().oauth().is_none() {
                return Err(provider_error(
                    ProviderErrorKind::Unsupported,
                    UpstreamSendState::NotSent,
                ));
            }
            if diagnostic {
                break (lease, None);
            }
            match endpoint {
                SkydiveEndpoint::RealtimeSd => {
                    let pre_lease_observed = observed_calls
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(lease.account_id())
                        .flatten();
                    match try_claim_realtime_call(
                        SkydiveCallBinding {
                            resources: self.resources.clone(),
                            account: lease.account().clone(),
                            client_key: context.client_api_key_ref().clone(),
                            ttl: context
                                .account_selection_policy()
                                .session_affinity_ttl()
                                .max(SKYDIVE_CALL_ACTIVE_TTL),
                            owner: SkydiveCallOwner {
                                call_id: Uuid::new_v4().to_string(),
                                generation: dial_generation,
                                ingress_session: ingress_session_hash.to_owned(),
                                effective_session: match_session_hash.to_owned(),
                            },
                        },
                        pre_lease_observed.as_ref(),
                        use_effective_session,
                    )
                    .await?
                    {
                        ClaimOutcome::Claimed(reservation) => break (lease, Some(*reservation)),
                        ClaimOutcome::OccupiedByOther => {
                            let raced_id = lease.account_id().clone();
                            lease.release().await.map_err(map_selection_error)?;
                            // 预占竞争只说明此刻繁忙，下一次选号仍由租约前检查读取实时占用
                            occupied_by_other
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .insert(raced_id, false);
                        }
                    }
                }
                SkydiveEndpoint::FeedbackComplete
                | SkydiveEndpoint::TboPrimary
                | SkydiveEndpoint::WhamUsage
                | SkydiveEndpoint::AbInitialize => break (lease, None),
            }
        };
        let observed_call = observed_calls
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(lease.account_id())
            .flatten();
        Ok(SelectedSkydiveLease {
            lease,
            reservation,
            observed_call,
            bind_session_affinity,
        })
    }

    pub(super) async fn execute_skydive(
        self: Arc<Self>,
        request: ProviderHttpRequest,
        mut context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let Some(endpoint) = SkydiveEndpoint::parse(request.endpoint()) else {
            return Err(provider_error(
                ProviderErrorKind::Unsupported,
                UpstreamSendState::NotSent,
            ));
        };
        if request.method() != endpoint.expected_method()
            || request.payload().protocol() != OPENAI_PROTOCOL
            || (request.method() == ProviderHttpMethod::Get && !request.payload().body().is_empty())
        {
            return Err(ProviderError::invalid_request("Invalid Skydive request."));
        }
        if endpoint == SkydiveEndpoint::AbInitialize
            && gateway_protocol::request::validate_top_level_json_object(request.payload().body())
                .is_err()
        {
            return Err(ProviderError::invalid_request(
                "Statsig initialize request body must be a JSON object.",
            ));
        }
        context.require_group_feature(GroupFeature::Live)?;
        let response_origin = self.skydive_target_url(endpoint)?;
        let diagnostic = context.is_diagnostic_required_account();
        let session_affinity = (!diagnostic)
            .then(|| derive_skydive_session_affinity(&request, &[], context.client_api_key_ref()))
            .flatten();
        let initial_session_hash = session_affinity
            .as_ref()
            .map(|affinity| affinity.persistence_hash().to_owned())
            .unwrap_or_default();

        let dial_generation = if !diagnostic
            && matches!(
                endpoint,
                SkydiveEndpoint::RealtimeSd | SkydiveEndpoint::FeedbackComplete
            ) {
            context
                .provider_http_sequence(dial_sequence(
                    &self.resources,
                    context.client_api_key_ref(),
                    if endpoint == SkydiveEndpoint::RealtimeSd {
                        DialSequence::Allocate
                    } else {
                        DialSequence::Observe
                    },
                ))
                .await?
        } else {
            0
        };
        let (pinned_source, ingress_owner_deferred) =
            if !diagnostic && !initial_session_hash.is_empty() {
                self.resolve_ingress_call_source(
                    context.client_api_key_ref(),
                    &initial_session_hash,
                    endpoint,
                    (endpoint == SkydiveEndpoint::FeedbackComplete).then_some(dial_generation),
                )
                .await?
            } else {
                (None, false)
            };

        let provider_kind = ProviderKind::new(PROVIDER_NAME)
            .map_err(|_| provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent))?;
        let mut feedback_release = if endpoint == SkydiveEndpoint::FeedbackComplete
            && let Some(pin) = &pinned_source
            && context
                .account_scope()
                .is_none_or(|scope| scope.allows(&pin.account))
        {
            Some(
                SkydiveFeedbackRelease::prepare(
                    &self.resources,
                    &context,
                    &pin.owner.effective_session,
                    dial_generation,
                    Some(pin),
                )
                .await?,
            )
        } else {
            None
        };
        // 单条别名也可能指向上一次改写的会话，只有确认生效会话后才等待其账号
        let queue = context.account_selection_policy().queue_policy();
        let try_ingress_owner = queue.max_waiting > 0
            && pinned_source.as_ref().is_some_and(|pin| {
                pin.owner.effective_session != initial_session_hash
                    || context.matches_attempt_middleware(
                        OperationKind::ProviderHttp,
                        &provider_kind,
                        None,
                        &pin.account,
                    )
            });
        let selection_started_at = Instant::now();
        let selected = self
            .select_and_claim_skydive(
                &context,
                endpoint,
                &response_origin,
                // 共享入口的亲和账号不代表本次通话，先用可用租约执行 Attempt
                session_affinity
                    .as_ref()
                    .filter(|_| !ingress_owner_deferred),
                &initial_session_hash,
                &initial_session_hash,
                pinned_source.as_ref(),
                dial_generation,
                if try_ingress_owner {
                    SkydiveSelection::TryIngressOwner
                } else {
                    SkydiveSelection::Ingress
                },
            )
            .await;
        let selected = match selected {
            Ok(selected) => selected,
            Err(error) => {
                if let Some(release) = &mut feedback_release {
                    release.rollback().await;
                }
                return Err(error);
            }
        };
        // 保留入场快照供挂断和代数校验，临时租约不能代替原通话归属
        let ingress_owner_deferred = ingress_owner_deferred
            || (try_ingress_owner
                && pinned_source
                    .as_ref()
                    .is_some_and(|pin| !pin.matches(selected.lease.account())));
        let mut route = SkydiveRoute {
            selected,
            pinned: pinned_source,
            feedback_release,
            effective_session: None,
        };
        loop {
            let lease = &route.selected.lease;
            let account_id = lease.account_id().clone();
            // 主亲和可能仍在分流前的账号。重协商预占已核对账号和 OAuth 身份，试探其他会话的租约除外
            let call_matches = route
                .pinned
                .as_ref()
                .map(|pin| pin.matches(lease.account()))
                .or_else(|| {
                    let owner = route.selected.reservation.as_ref()?.existing_call()?;
                    let session = route
                        .effective_session
                        .as_ref()
                        .unwrap_or(&initial_session_hash);
                    (owner.effective_session == *session || owner.ingress_session == *session)
                        .then_some(true)
                });
            let relation = context
                .state_owner_relation(&provider_kind, &account_id, call_matches)
                .or_binding(lease.account_relation());
            let attempt = context.clone().with_account_relation(relation);
            let terminal_context = attempt.clone();
            let provider = Arc::clone(&self);
            let origin = response_origin.clone();
            let ingress = initial_session_hash.clone();
            let shared = Arc::new(Mutex::new(Some(route)));
            let terminal_route = Arc::clone(&shared);
            let (relocate, relocated) = tokio::sync::oneshot::channel();
            let execution = attempt.execute_middleware(
                Operation::ProviderHttp(request.clone()),
                provider_kind.clone(),
                None,
                account_id,
                Box::new(move |operation, headers| {
                    let route = terminal_route
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    Box::pin(async move {
                        let route = route.ok_or_else(|| store_error(UpstreamSendState::NotSent))?;
                        provider
                            .execute_selected_skydive(
                                terminal_context,
                                endpoint,
                                origin,
                                operation,
                                headers,
                                route,
                                relocate,
                                dial_generation,
                                ingress_owner_deferred,
                                ingress,
                                selection_started_at,
                            )
                            .await
                    })
                }),
            );
            // 中间件可能随账号改变，换号时终止旧链并从原始请求进入新账号的 Attempt
            tokio::select! {
                Ok(next) = relocated => route = next,
                result = execution => {
                    let unconsumed = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                    if let Some(mut route) = unconsumed {
                        if let Some(mut reservation) = route.selected.reservation {
                            reservation.rollback().await;
                        }
                        if let Some(release) = &mut route.feedback_release {
                            release.rollback().await;
                        }
                    }
                    return result;
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    async fn execute_selected_skydive(
        self: Arc<Self>,
        context: AttemptContext,
        endpoint: SkydiveEndpoint,
        response_origin: Url,
        operation: Operation,
        middleware_headers: Vec<MiddlewareHeader>,
        route: SkydiveRoute,
        relocate: tokio::sync::oneshot::Sender<SkydiveRoute>,
        dial_generation: u64,
        ingress_owner_deferred: bool,
        initial_session_hash: String,
        selection_started_at: Instant,
    ) -> Result<ProviderStream, ProviderError> {
        let SkydiveRoute {
            selected,
            pinned: mut pinned_source,
            mut feedback_release,
            effective_session,
        } = route;
        let SelectedSkydiveLease {
            mut lease,
            mut reservation,
            mut observed_call,
            bind_session_affinity,
        } = selected;
        let prepared = async {
            let Operation::ProviderHttp(request) = operation else {
                return Err(provider_error(
                    ProviderErrorKind::InvalidRequest,
                    UpstreamSendState::NotSent,
                ));
            };
            if request.endpoint() != endpoint.as_str()
                || request.method() != endpoint.expected_method()
                || request.payload().protocol() != OPENAI_PROTOCOL
                || (request.method() == ProviderHttpMethod::Get
                    && !request.payload().body().is_empty())
            {
                return Err(provider_error(
                    ProviderErrorKind::InvalidRequest,
                    UpstreamSendState::NotSent,
                ));
            }

            let provider_kind = ProviderKind::new(PROVIDER_NAME).map_err(|_| {
                provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent)
            })?;
            let diagnostic = context.is_diagnostic_required_account();
            let session_affinity = (!diagnostic)
                .then(|| {
                    derive_skydive_session_affinity(
                        &request,
                        &middleware_headers,
                        context.client_api_key_ref(),
                    )
                })
                .flatten();
            let session_hash = session_affinity
                .as_ref()
                .map(|affinity| affinity.persistence_hash().to_owned())
                .unwrap_or_default();
            let session_changed = session_hash != initial_session_hash;
            let resolve_after_attempt = session_changed || ingress_owner_deferred;
            if !diagnostic {
                let client = context.client_api_key_ref();
                let feedback = endpoint == SkydiveEndpoint::FeedbackComplete;
                let existing = reservation
                    .as_ref()
                    .and_then(SkydiveCallReservation::existing_call);
                let original = existing.filter(|owner| owner.effective_session == session_hash);
                let same_call = original.is_some();
                // 同会话可能已重新拨号，旧请求不能变为新通话的重协商
                if original.is_some_and(|owner| owner.generation > dial_generation) {
                    return Err(unavailable_before_send());
                }
                let prior_mismatch = reservation
                    .as_ref()
                    .and_then(|res| res.prior_session.as_deref())
                    .is_some_and(|prior| prior != session_hash);
                let mut blocked = (existing.is_some() && !same_call) || prior_mismatch;
                let mut new_owner = false;
                // 第二个账号只能确认同一目标会话，不能继续换号
                if effective_session
                    .as_ref()
                    .is_some_and(|expected| expected != &session_hash || blocked)
                {
                    return Err(unavailable_before_send());
                }
                // 未捕获归属的反馈等租约期间首拨可能已经完成，按最终会话重读账号及归属
                let refresh_feedback = feedback && pinned_source.is_none();
                if effective_session.is_none() || refresh_feedback {
                    let invalidated =
                        pinned_source.take_if(|pin| pin.owner.effective_session != session_hash);
                    if invalidated.is_some()
                        && let Some(mut release) = feedback_release.take()
                    {
                        release.rollback().await;
                    }
                    if ingress_owner_deferred && pinned_source.is_some() {
                        new_owner = true;
                    }
                    if reservation.is_none() && (resolve_after_attempt || refresh_feedback) {
                        observed_call = self
                            .resources
                            .load::<SkydiveCallState>(
                                SKYDIVE_CALL_DOMAIN,
                                lease.account_id().as_str(),
                            )
                            .await
                            .map_err(|_| store_error(UpstreamSendState::NotSent))?;
                    }
                    if bind_session_affinity
                        && observed_call.as_ref().is_some_and(|binding| {
                            binding.blocks(endpoint, lease.account(), client, &session_hash, true)
                        })
                        && !(feedback && pinned_source.is_some())
                    {
                        blocked = true;
                    }
                    if !same_call
                        && pinned_source.is_none()
                        && !session_hash.is_empty()
                        && (feedback || resolve_after_attempt || invalidated.is_some() || blocked)
                    {
                        // 先保留入站快照，再读生效会话，避免恰好在两次读取间完成改写
                        let feedback_cutoff = feedback.then_some(dial_generation);
                        let ingress_pending = if session_changed {
                            self.pending_feedback_index(
                                client,
                                &initial_session_hash,
                                feedback_cutoff,
                            )
                            .await?
                        } else {
                            Vec::new()
                        };
                        pinned_source = self
                            .effective_call_source(client, &session_hash, endpoint, feedback_cutoff)
                            .await?;
                        // 共享入站以正式归属优先，只有唯一且目标尚未确定的首拨可借用反馈的生效会话
                        if pinned_source.is_none() {
                            for entry in ingress_pending {
                                let Some((mut source, unresolved)) =
                                    entry.pending_source(&self.resources, client).await?
                                else {
                                    continue;
                                };
                                if !unresolved && source.owner.effective_session != session_hash {
                                    continue;
                                }
                                if pinned_source.is_some() {
                                    return Err(unavailable_before_send());
                                }
                                source.owner.effective_session = session_hash.clone();
                                pinned_source = Some(source);
                            }
                        }
                        new_owner = pinned_source
                            .as_ref()
                            .is_some_and(|pin| !pin.matches(lease.account()));
                        if feedback && let Some(pin) = &pinned_source {
                            if context
                                .account_scope()
                                .is_none_or(|scope| scope.allows(&pin.account))
                            {
                                feedback_release = Some(
                                    SkydiveFeedbackRelease::prepare(
                                        &self.resources,
                                        &context,
                                        &session_hash,
                                        dial_generation,
                                        Some(pin),
                                    )
                                    .await?,
                                );
                            }
                            blocked = false;
                        }
                    }
                }
                // 已挂断的旧请求不应再按软亲和换号或重跑另一账号的中间件
                if endpoint == SkydiveEndpoint::RealtimeSd {
                    // 重协商沿用原通话的代数，不能用本次协商较新的入场序号越过挂断
                    let observed_generation = original
                        .or_else(|| pinned_source.as_ref().map(|pin| &pin.owner))
                        .map_or(dial_generation, |owner| {
                            owner.generation.min(dial_generation)
                        });
                    ensure_call_open(
                        &self.resources,
                        client,
                        &session_hash,
                        observed_generation,
                        false,
                    )
                    .await?;
                }
                let preferred = context.account_selection_policy().account_affinity()
                    == gateway_core::account::AccountAffinity::Preferred;
                // 同一目标的反馈已在预占账号发出时，软亲和不能再拆开首拨与挂断
                let closing = if !blocked
                    && !new_owner
                    && let Some(res) = reservation.as_mut()
                    && !res.is_renegotiation()
                {
                    res.confirm_pending(&session_hash).await?
                } else {
                    false
                };
                if effective_session.is_none() {
                    if bind_session_affinity
                        && !same_call
                        && !blocked
                        && pinned_source.is_none()
                        && resolve_after_attempt
                        && !(preferred && closing)
                    {
                        match self
                            .selector
                            .validate_selected_affinity(
                                &mut lease,
                                session_affinity.as_ref(),
                                None,
                                context.account_selection_policy(),
                            )
                            .await
                        {
                            Ok(()) => {}
                            Err(CredentialSelectionError::SessionBound(_)) => blocked = true,
                            Err(error) => return Err(map_selection_error(error)),
                        }
                    }
                    if blocked || new_owner {
                        let keep = !blocked && !feedback && preferred;
                        let select = |stage| {
                            self.select_and_claim_skydive(
                                &context,
                                endpoint,
                                &response_origin,
                                session_affinity.as_ref(),
                                &initial_session_hash,
                                &session_hash,
                                pinned_source.as_ref(),
                                dial_generation,
                                stage,
                            )
                        };
                        let alternative = if keep {
                            match select(SkydiveSelection::TryOwner).await {
                                Ok(selected) => Some(selected),
                                Err(error)
                                    if error.kind()
                                        == ProviderErrorKind::AccountCapacityUnavailable =>
                                {
                                    None
                                }
                                Err(error) => return Err(error),
                            }
                        } else {
                            None
                        };
                        if !keep || alternative.is_some() {
                            if let Some(res) = reservation.as_mut() {
                                res.rollback().await;
                            }
                            lease.release().await.map_err(map_selection_error)?;
                            let selected = match alternative {
                                Some(selected) => selected,
                                None => select(SkydiveSelection::Effective).await?,
                            };
                            let _ = relocate.send(SkydiveRoute {
                                selected,
                                pinned: pinned_source,
                                feedback_release: feedback_release.take(),
                                effective_session: Some(session_hash),
                            });
                            // 外层 select 收到新租约后立即丢弃本条链，不让旧账号的插件处理新账号的响应
                            return std::future::pending().await;
                        }
                    }
                }
                match endpoint {
                    SkydiveEndpoint::RealtimeSd => {
                        // 只有尝试归属账号繁忙而回退到原租约时，才尚未确认预占
                        if new_owner
                            && let Some(res) = reservation.as_mut()
                            && !res.is_renegotiation()
                        {
                            res.confirm_pending(&session_hash).await?;
                        }
                    }
                    SkydiveEndpoint::FeedbackComplete => {
                        let captured = if let Some(source) = pinned_source {
                            if !source.matches(lease.account())
                                || source.owner.effective_session != session_hash
                            {
                                return Err(provider_error(
                                    ProviderErrorKind::AccountCapacityUnavailable,
                                    UpstreamSendState::NotSent,
                                )
                                .with_retry_prohibited());
                            }
                            Some(source)
                        } else if let Some(binding) = observed_call {
                            if binding.blocks(
                                endpoint,
                                lease.account(),
                                context.client_api_key_ref(),
                                &session_hash,
                                true,
                            ) {
                                return Err(provider_error(
                                    ProviderErrorKind::AccountCapacityUnavailable,
                                    UpstreamSendState::NotSent,
                                )
                                .with_retry_prohibited());
                            }
                            if binding.matches(lease.account())
                                && binding.owned_by(client)
                                && let SkydiveCallState::Call { owner, .. } = binding.record.data
                            {
                                Some(PinnedCallSource {
                                    account: lease.account_id().clone(),
                                    identity: crate::request_identity::oauth_identity_key(
                                        lease.account(),
                                    ),
                                    owner,
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        // 后发通话已经取代旧归属，不能把已知越界的目标降为无归属反馈
                        if captured
                            .as_ref()
                            .is_some_and(|pin| pin.owner.generation > dial_generation)
                        {
                            return Err(unavailable_before_send());
                        }
                        if !session_hash.is_empty() && feedback_release.is_none() {
                            feedback_release = Some(
                                SkydiveFeedbackRelease::prepare(
                                    &self.resources,
                                    &context,
                                    &session_hash,
                                    dial_generation,
                                    captured.as_ref(),
                                )
                                .await?,
                            );
                        }
                    }
                    SkydiveEndpoint::TboPrimary
                    | SkydiveEndpoint::WhamUsage
                    | SkydiveEndpoint::AbInitialize => {}
                }
            }

            let body = if endpoint == SkydiveEndpoint::AbInitialize {
                scope_statsig_initialize_body(request.payload().body(), lease.account())?
            } else {
                request.payload().body().clone()
            };
            let upstream_transport = UpstreamTransport::new(HTTP_JSON_TRANSPORT).map_err(|_| {
                provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent)
            })?;
            let client = self.client_for_request(&context, lease.account())?;
            let model_client = lease
                .authentication()
                .model_client_for_account(&client, lease.account())
                .map_err(|error| map_client_error(error, UpstreamSendState::NotSent, None).error)?;
            Ok((
                context,
                lease,
                request,
                body,
                session_affinity,
                feedback_release.take(),
                provider_kind,
                upstream_transport,
                client,
                model_client,
            ))
        }
        .await;
        let (
            context,
            lease,
            request,
            body,
            session_affinity,
            feedback_release,
            provider_kind,
            upstream_transport,
            client,
            model_client,
        ) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(reservation) = reservation.as_mut() {
                    reservation.rollback().await;
                }
                if let Some(release) = &mut feedback_release {
                    release.rollback().await;
                }
                return Err(error);
            }
        };

        let account_selection_wait_ms =
            u64::try_from(selection_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let lease = Arc::new(lease);
        let allows_account_state_mutation =
            lease.allows_account_state_mutation() && !endpoint.uses_statsig_origin();
        let outbound_middleware =
            context.outbound_middleware(provider_kind.clone(), None, lease.account_id().clone());
        let mut metadata = ProviderCallMetadata::for_provider_endpoint(
            provider_kind,
            lease.account_id().clone(),
            upstream_transport,
        )
        .with_account_snapshot(Some(
            gateway_core::account::AccountHistorySnapshot::from_account(lease.account()),
        ))
        .with_selection_observation(ProviderSelectionObservation::new(
            account_selection_wait_ms,
            lease.capacity_snapshot(),
        ));
        if allows_account_state_mutation {
            metadata = metadata.with_credential_revision(lease.account().revision());
        }

        let installation_id = client.profile_state().effective_installation_id(
            context.client_api_key_ref(),
            lease.account_id(),
            lease.installation_id(),
        );
        let content_type = request
            .headers()
            .iter()
            .find(|header| header.name().eq_ignore_ascii_case("content-type"))
            .and_then(|header| std::str::from_utf8(header.value()).ok())
            .map(str::to_owned);
        let protocol_headers = request
            .headers()
            .iter()
            .filter(|header| !header.name().eq_ignore_ascii_case("content-type"))
            .cloned()
            .collect::<Vec<_>>();
        let events = cold_skydive_stream(ColdSkydive {
            endpoint,
            installation_id,
            client: model_client
                .with_connection_budget(context.connection_budget().clone())
                .with_middleware_headers(middleware_headers)
                .with_outbound_middleware(outbound_middleware)
                .with_account_privacy(
                    context.privacy(),
                    context.cancellation().clone(),
                    lease.account(),
                    session_affinity
                        .as_ref()
                        .map(|affinity| affinity.persistence_hash()),
                ),
            reservation,
            feedback_release,
            response_origin,
            endpoint_query: request.query().map(str::to_owned),
            content_type,
            protocol_headers,
            body,
            context,
            provider: Arc::clone(&self),
            lease: Arc::clone(&lease),
        });
        let stream = ProviderStream::new(metadata, events, lease);
        Ok(if allows_account_state_mutation {
            stream.with_filtered_account_feedback(
                Arc::clone(&self.account_feedback),
                openai_failure_affects_account_score,
            )
        } else {
            stream
        })
    }
}

struct ColdSkydive {
    endpoint: SkydiveEndpoint,
    installation_id: String,
    client: CodexBackendClient,
    reservation: Option<SkydiveCallReservation>,
    feedback_release: Option<SkydiveFeedbackRelease>,
    response_origin: Url,
    endpoint_query: Option<String>,
    content_type: Option<String>,
    protocol_headers: Vec<ProviderHttpHeader>,
    body: Bytes,
    context: AttemptContext,
    provider: Arc<CodexProvider>,
    lease: Arc<CodexCredentialLease>,
}

fn cold_skydive_stream(mut request: ColdSkydive) -> EventStream {
    Box::pin(async_stream::try_stream! {
        let provider = &request.provider;
        let uses_statsig_origin = request.endpoint.uses_statsig_origin();
        let allows_account_state_mutation =
            request.lease.allows_account_state_mutation() && !uses_statsig_origin;
        let failure_context = OpenAiFailureContext {
            lease: &request.lease,
            client: &request.client,
            image_endpoint: false,
            selector: &provider.selector,
            quota: &provider.quota,
            response_origin: &request.response_origin,
            cyber_policy_scope: None,
            allows_account_state_mutation,
            upstream_model: None,
        };
        let active_account = request.lease.account().clone();
        let cookie_header = if uses_statsig_origin {
            None
        } else {
            build_cookie_header(request.lease.cookies())?
        };
        let authorization = request
            .lease
            .authentication()
            .authorization_header()
            .map_err(|_| {
                provider_error(ProviderErrorKind::Unauthorized, UpstreamSendState::NotSent)
            })?;
        let account_selection = CodexAccountSelectionTelemetry::new(
            request.lease.affinity_hit(),
            request.lease.escape_reason(),
            request.lease.account_switch(),
        );
        let trace = request.context.trace();
        let request_context = codex_request_context(
            &request.context,
            &active_account,
            &request.installation_id,
            &authorization,
            cookie_header.as_ref(),
            account_selection,
        )
        .with_trace(&trace);

        let deadline = request.context.deadline();
        if deadline.is_elapsed() {
            if let Some(reservation) = request.reservation.as_mut() {
                reservation.rollback().await;
            }
            if let Some(release) = request.feedback_release.as_mut() {
                release.rollback().await;
            }
            Err(provider_error(ProviderErrorKind::Timeout, UpstreamSendState::NotSent))?;
            return;
        }
        let cancellation = request.context.cancellation().clone();
        let url = request.response_origin.to_string();
        let handshake_failure = |error| map_handshake_attempt_error(error, &active_account);
        let client_failure = |error| {
            log_client_upstream_error(
                UpstreamErrorLogContext::new(&request.context, &active_account, None),
                &error,
            );
            handshake_failure(CodexHandshakeAttemptError::Client(error))
        };
        let mut handoff = None;
        let attempt = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(handshake_failure(CodexHandshakeAttemptError::Cancelled)),
            _ = deadline.wait() => Err(handshake_failure(CodexHandshakeAttemptError::Timeout)),
            response = async {
                let outbound = if uses_statsig_origin {
                    request
                        .client
                        .prepare_skydive_statsig_request(
                            url,
                            request.endpoint_query.as_deref(),
                            &request.protocol_headers,
                            request.body.clone(),
                            request_context,
                        )
                        .await
                } else {
                    request
                        .client
                        .prepare_skydive_chatgpt_request(
                            request.endpoint.http_method(),
                            url,
                            request.endpoint_query.as_deref(),
                            request.content_type.as_deref(),
                            &request.protocol_headers,
                            request.body.clone(),
                            request.endpoint == SkydiveEndpoint::FeedbackComplete,
                            request_context,
                        )
                        .await
                }.map_err(client_failure)?;
                if let Some(reservation) = &request.reservation {
                    reservation.binding.verify_before_send().await.map_err(MappedProviderFailure::plain)?;
                }
                if let Some(release) = &mut request.feedback_release {
                    release.verify_before_send(provider, &active_account)
                        .await.map_err(MappedProviderFailure::plain)?;
                }
                // 收到状态码就接手本地操作，后续取消或断流不能撤销建连、挂断和冲突冷却
                request.client.execute_skydive_http(outbound, request_context, |status| {
                    if status.is_success() {
                        if let Some(reservation) = request.reservation.take() {
                            handoff = Some(tokio::spawn(reservation.establish()));
                        } else if let Some(release) = request.feedback_release.take() {
                            handoff = Some(tokio::spawn(release.release(active_account.clone())));
                        }
                    } else if status == StatusCode::CONFLICT && let Some(reservation) = request.reservation.take() {
                        handoff = Some(tokio::spawn(reservation.cool_down()));
                    }
                }).await.map_err(client_failure)
            } => response,
        };
        let handled = handoff.is_some();
        if let Some(task) = handoff {
            task.await.map_err(|_| store_error(UpstreamSendState::Sent))??;
        }
        let response = match attempt {
            Ok(response) => response,
            Err(mut failure) => {
                let was_renegotiation = request
                    .reservation
                    .as_ref()
                    .is_some_and(SkydiveCallReservation::is_renegotiation);
                if uses_statsig_origin {
                    failure.capture_response_cookies = false;
                }
                if let Some(reservation) = request.reservation.as_mut() {
                    reservation.rollback().await;
                }
                if let Some(release) = request.feedback_release.as_mut() {
                    release.rollback().await;
                }
                if handled
                    || (request.endpoint == SkydiveEndpoint::FeedbackComplete
                    && failure.error.send_state() != UpstreamSendState::NotSent)
                    || (request.endpoint == SkydiveEndpoint::RealtimeSd && was_renegotiation)
                {
                    failure.error = failure.error.with_retry_prohibited();
                }
                if let Some(observation) = failure.observation.take() {
                    yield ProviderEvent::observation(observation);
                }
                apply_failure(&failure_context, &active_account, &failure).await;
                Err(failure.error)?;
                return;
            }
        };

        let mut metrics = response.transport_metrics;
        metrics.first_event_ms = Some(
            i64::try_from(request.context.timing_started_at().elapsed().as_millis())
                .unwrap_or(i64::MAX),
        );
        if let Some(snapshot) = codex_response_observation(
            CodexBackendTransport::HttpJson,
            &response.diagnostics,
            &response.response_metadata,
            &metrics,
            None,
            openai_response_timings(&metrics, &response.response_metadata),
        ) {
            yield ProviderEvent::observation(snapshot);
        }

        if allows_account_state_mutation {
            synchronize_passive_quota_headers(
                &provider.quota,
                &active_account,
                &response.rate_limit_headers,
                response.diagnostics.headers_observed_at,
                false,
                true,
            )
            .await;
            if !response.set_cookie_headers.is_empty()
                && let Err(error) = provider
                    .selector
                    .capture_response_cookies(
                        &active_account,
                        request.lease.cloudflare_cookies(),
                        response
                            .diagnostics
                            .response_origin
                            .as_ref()
                            .unwrap_or(&request.response_origin),
                        &response.set_cookie_headers,
                    )
                    .await
            {
                match error {
                    CredentialSelectionError::RevisionConflict(_) => tracing::debug!(
                        account_id = %active_account.id(),
                        credential_revision = active_account.revision().get(),
                        "Skipped OpenAI response cookies after credential revision changed"
                    ),
                    error => tracing::warn!(
                        account_id = %active_account.id(),
                        error = %error,
                        "Failed to persist OpenAI Skydive response cookies"
                    ),
                }
            }
            provider
                .selector
                .record_success(
                    &active_account,
                    request.lease.account().revision(),
                    request.lease.authentication(),
                )
                .await;
        }

        let response_meta =
            ResponseMeta::for_provider_endpoint(request.context.request_id().as_str());
        yield ProviderEvent::canonical(GatewayEvent::Started(response_meta.clone()));
        let wire = ProtocolWireEvent::raw_http_body(OPENAI_PROTOCOL, response.body).map_err(|_| {
            provider_error(ProviderErrorKind::Protocol, UpstreamSendState::Sent)
        })?;
        yield ProviderEvent::wire(wire);
        yield ProviderEvent::canonical(GatewayEvent::Completed(
            response_meta.with_finish_reason(FinishReason::Stop),
        ));
    })
}
