//! 只允许脱敏进度进入持久化事务，外部凭据交换在事务外执行

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use uuid::Uuid;

use crate::model::{AdminError, MutationActor, import_tasks::ImportTaskItem};

#[derive(Clone, PartialEq, Eq)]
pub struct ImportTaskRecord {
    pub task_id: Uuid,
    pub submission_id: Uuid,
    pub fingerprint: [u8; 32],
    pub actor: MutationActor,
    pub lease_owner: String,
    pub generation: i64,
    pub lease_until: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub stop_requested: bool,
    pub items: Vec<ImportTaskItem>,
}

pub enum ImportTaskScope {
    Active,
    Task(Uuid),
    Retained,
}

pub type ImportTaskEdit<'a> =
    dyn FnMut(&mut Vec<ImportTaskRecord>, DateTime<Utc>) -> Result<(), AdminError> + Send + 'a;

pub trait ImportTaskStore: Send + Sync {
    /// 串行读取有界集合并同步执行一次更新，提交后才可开始已领取的工作
    fn transact<'a>(
        &'a self,
        scope: ImportTaskScope,
        edit: &'a mut ImportTaskEdit<'_>,
    ) -> BoxFuture<'a, Result<(), AdminError>>;
}
