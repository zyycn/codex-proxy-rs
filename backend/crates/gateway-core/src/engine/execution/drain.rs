//! 停止登记并排空在途执行，超时后取消剩余执行，等待终态、费用和并发释放交接

use crate::{engine::ModelRequestId, lifecycle::CancellationToken};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub(super) struct ExecutionDrain {
    state: Mutex<State>,
    pub(super) draining: CancellationToken,
    drained: CancellationToken,
}

#[derive(Default)]
struct State {
    closing: bool,
    active: HashMap<ModelRequestId, CancellationToken>,
}

pub(super) struct ExecutionGuard {
    drain: Arc<ExecutionDrain>,
    request_id: ModelRequestId,
}

impl ExecutionDrain {
    pub(super) fn register(
        self: &Arc<Self>,
        request_id: &ModelRequestId,
        cancellation: &CancellationToken,
    ) -> Option<ExecutionGuard> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closing {
            return None;
        }
        let previous = state
            .active
            .insert(request_id.clone(), cancellation.clone());
        debug_assert!(previous.is_none(), "model request IDs must be unique");
        Some(ExecutionGuard {
            drain: Arc::clone(self),
            request_id: request_id.clone(),
        })
    }

    pub(super) async fn close(&self, cancel: bool) {
        // 关入口与获取在途集合共用一次加锁，唤醒执行任务时不持锁
        let (empty, active) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closing = true;
            let active = if cancel {
                state.active.values().cloned().collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            (state.active.is_empty(), active)
        };
        self.draining.cancel();
        if empty {
            self.drained.cancel();
        }
        for cancellation in active {
            cancellation.cancel();
        }
        self.drained.cancelled().await;
    }
}

impl Drop for ExecutionGuard {
    fn drop(&mut self) {
        let mut state = self
            .drain
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active.remove(&self.request_id);
        if state.closing && state.active.is_empty() {
            drop(state);
            self.drain.drained.cancel();
        }
    }
}
