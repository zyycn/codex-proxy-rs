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
    pub(in crate::transport::websocket) async fn acquire_http(
        &self,
        mut key: CodexWebSocketPoolKey,
        history: &CodexResponsesRequest,
        search: bool,
        proxy: Option<&OutboundProxy>,
    ) -> WebSocketPoolAcquire {
        let deadline = Instant::now() + self.fast_path_budget();
        let busy = || WebSocketPoolAcquire::Bypass(WebSocketPoolBypassReason::Busy);
        // 一旦参与分支竞争，其他请求取消或归还连接都不能重置等待期限
        let mut target = PoolTarget::Standard;
        loop {
            if matches!(target, PoolTarget::HttpBranch) && Instant::now() >= deadline {
                return busy();
            }
            let changed = self.capacity_changed.notified();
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
                let acquired = tokio::select! {
                    biased;
                    () = sleep_until(deadline), if matches!(target, PoolTarget::HttpBranch) => return busy(),
                    acquired = self.acquire(&key, target, search, proxy, None) => acquired,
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
