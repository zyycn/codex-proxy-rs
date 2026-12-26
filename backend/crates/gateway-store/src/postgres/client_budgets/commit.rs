//! 合并同一网关上已持久化终结事实的同 Key 结算，每个请求等到账本事务确认

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, Weak},
};

use gateway_core::engine::budget::{ClientBudgetCharge, ClientBudgetError};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

use super::{PgClientBudgetStore, WRITE_BATCH_SIZE};

type Receipt = oneshot::Sender<Result<(), ClientBudgetError>>;

#[derive(Default)]
struct KeyCommits {
    writing: AsyncMutex<()>,
    ready: Mutex<VecDeque<(ClientBudgetCharge, Receipt)>>,
}

#[derive(Default)]
pub(super) struct CommitBatches(Mutex<BTreeMap<String, Weak<KeyCommits>>>);

impl CommitBatches {
    pub(super) fn prune(&self) -> Result<(), ClientBudgetError> {
        self.0
            .lock()
            .map_err(|_| ClientBudgetError(None))?
            .retain(|_, queue| queue.strong_count() > 0);
        Ok(())
    }

    fn for_key(&self, key: &str) -> Result<Arc<KeyCommits>, ClientBudgetError> {
        let mut entries = self.0.lock().map_err(|_| ClientBudgetError(None))?;
        if let Some(queue) = entries.get(key).and_then(Weak::upgrade) {
            return Ok(queue);
        }
        let queue = Arc::new(KeyCommits::default());
        entries.insert(key.to_owned(), Arc::downgrade(&queue));
        Ok(queue)
    }

    pub(super) async fn commit(
        &self,
        store: &PgClientBudgetStore,
        charge: &ClientBudgetCharge,
    ) -> Result<(), ClientBudgetError> {
        let key = charge.key_id.as_str();
        let queue = self.for_key(key)?;
        let (receipt, mut confirmation) = oneshot::channel();
        queue
            .ready
            .lock()
            .map_err(|_| ClientBudgetError(None))?
            .push_back((charge.clone(), receipt));
        loop {
            // 首笔立即提交，等待同一把锁的后续请求自然成批，不额外等待凑批
            let _writing = tokio::select! {
                biased;
                result = &mut confirmation => return result.map_err(|_| ClientBudgetError(None))?,
                guard = queue.writing.lock() => guard,
            };
            let (charges, receipts): (Vec<_>, Vec<_>) = {
                let mut ready = queue.ready.lock().map_err(|_| ClientBudgetError(None))?;
                let size = ready.len().min(WRITE_BATCH_SIZE);
                ready.drain(..size).unzip()
            };
            if !charges.is_empty() {
                let result = store.commit_charges(key, &charges).await;
                // 执行者中途被取消时，通道关闭使同批等待方按原请求 ID 进入重试队列
                for receipt in receipts {
                    let _ = receipt.send(result.clone());
                }
            }
        }
    }
}
