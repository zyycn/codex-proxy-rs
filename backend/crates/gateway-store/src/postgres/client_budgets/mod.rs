//! 客户端预算的持久化、窗口变更与有界结算队列入口

mod buffer;
mod commit;
mod journal;
mod store;
pub(super) mod windows;

// 约束单次准入或发送前确认的总等待时间，包含连接池排队
const ADMISSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
const WRITE_BATCH_SIZE: usize = 32;
const DEFAULT_PENDING_CAPACITY: std::num::NonZeroUsize =
    std::num::NonZeroUsize::new(4_096).expect("non-zero queue capacity");

pub use buffer::{BufferedClientBudgetStore, ClientBudgetWriter};
pub use store::PgClientBudgetStore;
pub(super) use store::{load_client_key_budgets, read_client_key_budgets, reset_client_key_budget};
