//! 插件调用与迁移共用实例锁，维护额外独占执行权

use std::sync::Arc;

use crate::postgres::AdvisorySession;
use async_trait::async_trait;
use gateway_admin::{
    model::Revision,
    ports::plugins::{
        PluginCallGuard, PluginStateStoreError, PluginStateStoreErrorKind, PluginStateStoreResult,
    },
};
use sqlx::Connection as _;
use tokio::sync::Mutex;

use super::PgPluginStore;

struct CallGuard {
    session: Mutex<AdvisorySession>,
    id: uuid::Uuid,
    digest: String,
    revision: i64,
}

fn unavailable(_: sqlx::Error) -> PluginStateStoreError {
    PluginStateStoreError::new(PluginStateStoreErrorKind::Unavailable)
}

#[async_trait]
impl PluginCallGuard for CallGuard {
    async fn check(&self, require_current: bool) -> PluginStateStoreResult<bool> {
        let mut session = self.session.lock().await;
        if !require_current {
            session.connection().ping().await.map_err(unavailable)?;
            return Ok(true);
        }
        sqlx::query_scalar(
            "select exists (select 1 from plugin_instances
                where id=$1 and artifact_sha256=$2 and revision=$3 and enabled)",
        )
        .bind(self.id)
        .bind(&self.digest)
        .bind(self.revision)
        .fetch_one(session.connection())
        .await
        .map_err(unavailable)
    }
}

pub(super) async fn enter(
    store: &PgPluginStore,
    id: &str,
    digest: &str,
    revision: Revision,
    maintenance: bool,
) -> PluginStateStoreResult<Option<Arc<dyn PluginCallGuard>>> {
    let invalid = || PluginStateStoreError::new(PluginStateStoreErrorKind::Invalid);
    let id = uuid::Uuid::parse_str(id).map_err(|_| invalid())?;
    let revision = i64::try_from(revision.get()).map_err(|_| invalid())?;
    let Some(mut session) = store
        .advisory_sessions
        .try_acquire()
        .await
        .map_err(unavailable)?
    else {
        return Ok(None);
    };
    let shared: bool =
        sqlx::query_scalar("select pg_try_advisory_lock_shared(hashtextextended($1, 739220))")
            .bind(id.to_string())
            .fetch_one(session.connection())
            .await
            .map_err(unavailable)?;
    if !shared {
        return Ok(None);
    }
    if maintenance {
        let acquired: bool =
            sqlx::query_scalar("select pg_try_advisory_lock(hashtextextended($1, 739222))")
                .bind(id.to_string())
                .fetch_one(session.connection())
                .await
                .map_err(unavailable)?;
        if !acquired {
            return Ok(None);
        }
    }
    let guard = Arc::new(CallGuard {
        session: Mutex::new(session),
        id,
        digest: digest.to_owned(),
        revision,
    });
    if !guard.check(true).await? {
        return Ok(None);
    }
    Ok(Some(guard))
}
