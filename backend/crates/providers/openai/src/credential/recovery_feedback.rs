//! OpenAI 账号的 OAuth 拒绝记录与 Cloudflare 连续失败反馈

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, SystemTime};

use gateway_core::account::{CredentialRevision, ProviderAccountId};

const STALE_AFTER: Duration = Duration::from_secs(60 * 60);
const CHALLENGE_BACKOFF: [Duration; 4] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(90),
    Duration::from_secs(120),
];
const PATH_BLOCK_THRESHOLD: usize = 3;

#[derive(Default)]
pub(super) struct RecoveryFeedback {
    // 跨账号条目重建仍保持顺序，较早的成功不能清除后来创建的记录
    last_observation: u64,
    accounts: HashMap<ProviderAccountId, AccountFeedback>,
}

struct AccountFeedback {
    observed_at: SystemTime,
    rejection: Option<TokenRejection>,
    challenges: VecDeque<u64>,
    path_blocks: VecDeque<u64>,
}

#[derive(Clone, Copy)]
struct TokenRejection {
    /// 首次被拒并交给续期的版本；后续 401 不会再授予一次续期
    refresh_requested_at: CredentialRevision,
    last_observation: u64,
}

impl AccountFeedback {
    fn is_active(&self, now: SystemTime) -> bool {
        !matches!(now.duration_since(self.observed_at), Ok(age) if age > STALE_AFTER)
    }
}

// 超过最大退避或失效阈值的旧失败不会再影响决策
fn record_failure(streak: &mut VecDeque<u64>, observation: u64, limit: usize) -> usize {
    if streak.len() == limit {
        streak.pop_front();
    }
    streak.push_back(observation);
    streak.len()
}

impl RecoveryFeedback {
    fn active_account(
        &mut self,
        id: &ProviderAccountId,
        now: SystemTime,
    ) -> Option<&AccountFeedback> {
        if !self.accounts.get(id)?.is_active(now) {
            self.accounts.remove(id);
            return None;
        }
        self.accounts.get(id)
    }

    fn next_failure(
        &mut self,
        id: &ProviderAccountId,
        now: SystemTime,
    ) -> (u64, &mut AccountFeedback) {
        self.accounts.retain(|_, state| state.is_active(now));
        self.last_observation += 1;
        let state = self
            .accounts
            .entry(id.clone())
            .or_insert_with(|| AccountFeedback {
                observed_at: now,
                rejection: None,
                challenges: VecDeque::new(),
                path_blocks: VecDeque::new(),
            });
        state.observed_at = now;
        (self.last_observation, state)
    }

    pub(super) fn challenge_delay(
        &mut self,
        id: &ProviderAccountId,
        now: SystemTime,
        retry_after: Option<Duration>,
    ) -> Duration {
        let (order, state) = self.next_failure(id, now);
        let count = record_failure(&mut state.challenges, order, CHALLENGE_BACKOFF.len());
        retry_after
            .unwrap_or_default()
            .max(CHALLENGE_BACKOFF[count - 1])
    }

    pub(super) fn path_block_reached_limit(
        &mut self,
        id: &ProviderAccountId,
        now: SystemTime,
    ) -> bool {
        let (order, state) = self.next_failure(id, now);
        record_failure(&mut state.path_blocks, order, PATH_BLOCK_THRESHOLD) == PATH_BLOCK_THRESHOLD
    }

    pub(super) fn pending_refresh(
        &mut self,
        id: &ProviderAccountId,
        now: SystemTime,
    ) -> Option<CredentialRevision> {
        self.active_account(id, now)?
            .rejection
            .map(|rejected| rejected.refresh_requested_at)
    }

    pub(super) fn record_rejection(
        &mut self,
        id: &ProviderAccountId,
        refresh_requested_at: CredentialRevision,
        now: SystemTime,
    ) {
        let (order, state) = self.next_failure(id, now);
        if state
            .rejection
            .is_none_or(|rejected| rejected.refresh_requested_at <= refresh_requested_at)
        {
            state.rejection = Some(TokenRejection {
                refresh_requested_at,
                last_observation: order,
            });
        }
    }

    /// 在任何异步核对之前记下已观察到的失败范围
    pub(super) fn success_boundary(
        &mut self,
        id: &ProviderAccountId,
        now: SystemTime,
    ) -> Option<u64> {
        self.active_account(id, now)?;
        Some(self.last_observation)
    }

    pub(super) fn confirm_success(
        &mut self,
        id: &ProviderAccountId,
        through: u64,
        sent: CredentialRevision,
    ) {
        let Some(state) = self.accounts.get_mut(id) else {
            return;
        };
        if state.rejection.is_some_and(|rejected| {
            rejected.refresh_requested_at < sent && rejected.last_observation <= through
        }) {
            state.rejection = None;
        }
        state.challenges.retain(|order| *order > through);
        state.path_blocks.retain(|order| *order > through);
        if state.challenges.is_empty() && state.path_blocks.is_empty() && state.rejection.is_none()
        {
            self.accounts.remove(id);
        }
    }
}
