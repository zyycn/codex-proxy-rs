//! 账号与模型的近期请求计数，按秒滚动并在进程内回收过期记录

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use crate::identity::ProviderKind;

use super::ProviderAccountId;

const WINDOW_SECONDS: u64 = 60;

/// 快照内容不满足账号标识、秒桶或计数约束
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("recent request snapshot is invalid")]
pub struct InvalidRecentRequestSnapshot;

/// 可丢失的近期请求快照，保留观测时间与每个秒桶的年龄
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RecentRequestSnapshot {
    captured_at: SystemTime,
    windows: Vec<PersistedWindow>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct PersistedWindow {
    provider: ProviderKind,
    account: String,
    model: String,
    buckets: Vec<(Duration, u64)>,
}

#[derive(Debug)]
pub(super) struct RecentRequests {
    epoch: Instant,
    last_cleanup: u64,
    windows: HashMap<(ProviderKind, ProviderAccountId, String), RequestWindow>,
}

#[derive(Debug)]
struct RequestWindow {
    buckets: [u64; WINDOW_SECONDS as usize],
    second: u64,
    total: u64,
}

impl RequestWindow {
    fn advance(&mut self, second: u64) {
        let elapsed = second.saturating_sub(self.second);
        if elapsed >= WINDOW_SECONDS {
            self.buckets.fill(0);
            self.total = 0;
        } else {
            for offset in 1..=elapsed {
                let index = ((self.second + offset) % WINDOW_SECONDS) as usize;
                self.total -= self.buckets[index];
                self.buckets[index] = 0;
            }
        }
        self.second = self.second.max(second);
    }
}

impl Default for RecentRequests {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            last_cleanup: 0,
            windows: HashMap::new(),
        }
    }
}

impl RecentRequests {
    pub(super) fn snapshot(&mut self, now: Instant, wall_now: SystemTime) -> RecentRequestSnapshot {
        let second = self.second(now);
        let mut windows = Vec::with_capacity(self.windows.len());
        for ((provider, account, model), window) in &mut self.windows {
            window.advance(second);
            if window.total == 0 {
                continue;
            }
            let buckets = (0..WINDOW_SECONDS.min(second + 1))
                .filter_map(|age| {
                    let index = ((second - age) % WINDOW_SECONDS) as usize;
                    let count = window.buckets[index];
                    (count > 0).then(|| {
                        let started = self.epoch + Duration::from_secs(second - age);
                        (now.saturating_duration_since(started), count)
                    })
                })
                .collect();
            windows.push(PersistedWindow {
                provider: provider.clone(),
                account: account.as_str().to_owned(),
                model: model.clone(),
                buckets,
            });
        }
        RecentRequestSnapshot {
            captured_at: wall_now,
            windows,
        }
    }

    pub(super) fn restore(
        snapshot: RecentRequestSnapshot,
        now: Instant,
        wall_now: SystemTime,
    ) -> Result<Self, InvalidRecentRequestSnapshot> {
        let mut restored = Self {
            epoch: now,
            last_cleanup: 0,
            windows: HashMap::new(),
        };
        // 墙钟只用于跨进程计算停机时长，回拨或过期快照从空窗口重新积累
        let Ok(downtime) = wall_now.duration_since(snapshot.captured_at) else {
            return Ok(restored);
        };
        if downtime.as_secs() >= WINDOW_SECONDS {
            return Ok(restored);
        }
        // 单调时钟无法容纳完整窗口时重新积累，避免延长历史计数寿命
        let Some(epoch) = now.checked_sub(Duration::from_secs(WINDOW_SECONDS)) else {
            return Ok(restored);
        };
        restored.epoch = epoch;
        let second = restored.second(now);
        for entry in snapshot.windows {
            let account =
                ProviderAccountId::new(entry.account).map_err(|_| InvalidRecentRequestSnapshot)?;
            if entry.buckets.len() > WINDOW_SECONDS as usize {
                return Err(InvalidRecentRequestSnapshot);
            }
            let mut window = RequestWindow {
                buckets: [0; WINDOW_SECONDS as usize],
                second,
                total: 0,
            };
            for (age, count) in entry.buckets {
                let age = age.saturating_add(downtime);
                if age.as_secs() >= WINDOW_SECONDS || count == 0 {
                    continue;
                }
                let Some(started) = now.checked_sub(age) else {
                    continue;
                };
                let offset = started.saturating_duration_since(restored.epoch).as_secs();
                let index = (offset % WINDOW_SECONDS) as usize;
                window.buckets[index] = window.buckets[index]
                    .checked_add(count)
                    .ok_or(InvalidRecentRequestSnapshot)?;
                window.total = window
                    .total
                    .checked_add(count)
                    .ok_or(InvalidRecentRequestSnapshot)?;
            }
            if window.total > 0 {
                restored
                    .windows
                    .insert((entry.provider, account, entry.model), window);
            }
        }
        Ok(restored)
    }

    fn second(&mut self, now: Instant) -> u64 {
        let second = now
            .checked_duration_since(self.epoch)
            .unwrap_or_default()
            .as_secs();
        if second.saturating_sub(self.last_cleanup) >= WINDOW_SECONDS {
            self.windows.retain(|_, window| {
                window.advance(second);
                window.total > 0
            });
            self.last_cleanup = second;
        }
        second
    }

    pub(super) fn record(
        &mut self,
        provider: &ProviderKind,
        account: &ProviderAccountId,
        model: &str,
        started_at: Instant,
        now: Instant,
    ) {
        // 首个响应确认请求已发送，使用 attempt 开始时间，避免慢响应挤到完成时刻
        if now.saturating_duration_since(started_at).as_secs() >= WINDOW_SECONDS {
            return;
        }
        let second = self.second(now);
        let started = started_at
            .checked_duration_since(self.epoch)
            .unwrap_or_default()
            .as_secs();
        let window = self
            .windows
            .entry((provider.clone(), account.clone(), model.to_owned()))
            .or_insert(RequestWindow {
                buckets: [0; WINDOW_SECONDS as usize],
                second,
                total: 0,
            });
        window.advance(second);
        if window.second.saturating_sub(started) < WINDOW_SECONDS {
            window.buckets[(started % WINDOW_SECONDS) as usize] += 1;
            window.total += 1;
        }
    }

    pub(super) fn count(
        &mut self,
        provider: &ProviderKind,
        account: &ProviderAccountId,
        model: &str,
        now: Instant,
    ) -> u64 {
        let second = self.second(now);
        let Some(window) =
            self.windows
                .get_mut(&(provider.clone(), account.clone(), model.to_owned()))
        else {
            return 0;
        };
        window.advance(second);
        window.total
    }
}
