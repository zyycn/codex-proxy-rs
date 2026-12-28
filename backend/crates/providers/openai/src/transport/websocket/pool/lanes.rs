//! HTTP 完整历史的并发分支选路

use gateway_core::account::OutboundProxy;
use tokio::time::{Instant, sleep, sleep_until};

use super::super::continuation::Prefix;
use super::capacity::SHARED_RETRY_INTERVAL;
use super::state::WebSocketPoolSlot;
use super::{
    CodexWebSocketPool, CodexWebSocketPoolKey, PoolTarget, WebSocketPoolAcquire,
    WebSocketPoolBypassReason,
};
use crate::transport::protocol::responses::CodexResponsesRequest;

// 一个主请求和两个并发分支共用现有的握手与代理容量，不按请求数无限扩池
const HTTP_LANES: u8 = 3;

impl CodexWebSocketPool {
    fn has_idle_http_lane(&self, key: &mut CodexWebSocketPoolKey) -> bool {
        let state = self.lock_state();
        (0..HTTP_LANES).any(|lane| {
            key.http_lane = lane;
            matches!(state.slots.get(key), Some(WebSocketPoolSlot::Idle { .. }))
        })
    }

    pub(in crate::transport::websocket) async fn acquire_http(
        &self,
        mut key: CodexWebSocketPoolKey,
        history: &CodexResponsesRequest,
        search: bool,
        proxy: Option<&OutboundProxy>,
    ) -> WebSocketPoolAcquire {
        let deadline = Instant::now() + self.fast_path_budget();
        let busy = || WebSocketPoolAcquire::Bypass(WebSocketPoolBypassReason::Busy);
        if history.fresh_http_history {
            // 旧分支可能匹配相同前缀，只尝试空位，容量不足时沿用发送前回退
            let vacant = {
                let state = self.lock_state();
                (0..HTTP_LANES).any(|lane| {
                    key.http_lane = lane;
                    !state.slots.contains_key(&key)
                })
            };
            if !vacant {
                return busy();
            }
            let acquire = self.acquire(&key, PoolTarget::FreshHttpBranch, search, proxy, None);
            return tokio::time::timeout_at(deadline, acquire)
                .await
                .unwrap_or_else(|_| busy());
        }
        // 一旦参与分支竞争，其他请求取消或归还连接都不能重置等待期限
        let mut target = PoolTarget::Standard;
        'route: loop {
            if matches!(target, PoolTarget::HttpBranch) && Instant::now() >= deadline {
                return busy();
            }
            let changed = self.capacity_changed.notified();
            tokio::pin!(changed);
            let mut idle = None;
            let mut vacant = None;
            let mut candidates = [None; HTTP_LANES as usize];
            {
                let state = self.lock_state();
                for lane in 0..HTTP_LANES {
                    key.http_lane = lane;
                    match state.slots.get(&key) {
                        Some(WebSocketPoolSlot::Idle { connection, .. }) => {
                            idle.get_or_insert(lane);
                            candidates[usize::from(lane)] = connection.continuation.http_prefixes();
                        }
                        None => {
                            vacant.get_or_insert(lane);
                        }
                        _ => target = PoolTarget::HttpBranch,
                    }
                }
            }
            if let Some(lane) = idle.or(vacant) {
                let histories = (0..HTTP_LANES)
                    .zip(candidates)
                    .filter_map(|(lane, prefixes)| Some((lane, prefixes?)));
                key.http_lane = Prefix::preferred_lane(history, histories).unwrap_or(lane);
                // 快照只用于选路，租约、连接寿命、握手和代理准入仍由原路径复核
                let parallel = matches!(target, PoolTarget::HttpBranch);
                let watch_returns =
                    parallel && proxy.is_some() && self.shared_proxy_budget().is_some();
                let mut probe = None;
                let acquire = self.acquire(&key, target, search, proxy, None);
                tokio::pin!(acquire);
                let acquired = loop {
                    tokio::select! {
                        biased;
                        () = sleep_until(deadline), if parallel => return busy(),
                        () = &mut changed, if watch_returns => {
                            // 通知覆盖整个池，先订阅再复查，其他会话归还时保留在途申请
                            changed.set(self.capacity_changed.notified());
                            if self.has_idle_http_lane(probe.get_or_insert_with(|| key.clone())) {
                                continue 'route;
                            }
                        }
                        result = &mut acquire => break result,
                    }
                };
                match acquired {
                    // 其他请求抢先占用候选时重新选路，代理名额耗尽则等连接归还
                    WebSocketPoolAcquire::Wait(_)
                    | WebSocketPoolAcquire::Bypass(WebSocketPoolBypassReason::Busy) => {
                        target = PoolTarget::HttpBranch;
                        if self.lock_state().slots.contains_key(&key) {
                            continue;
                        }
                    }
                    acquired => return acquired,
                }
            }
            tokio::select! {
                () = self.shutdown.cancelled() => return WebSocketPoolAcquire::Bypass(WebSocketPoolBypassReason::Closed),
                () = changed => {}
                () = sleep_until(deadline) => return busy(),
                // 远端释放不会通知本机，只有存在空位且需要共享代理名额时才轮询
                () = sleep(SHARED_RETRY_INTERVAL),
                    if vacant.is_some() && proxy.is_some() && self.shared_proxy_budget().is_some() => {}
            }
        }
    }
}
