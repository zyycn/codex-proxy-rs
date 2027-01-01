//! PostgreSQL 适配测试入口与隔离数据库夹具

use std::{str::FromStr, time::Duration};

use gateway_store::postgres::{
    ObservabilityQueryBudget, PgAdminAccountStore, PgAdminObservabilityStore,
    PgObservabilityRepository, connect_and_migrate,
};
use sqlx::{
    ConnectOptions as _, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use uuid::Uuid;

mod account_groups;
mod admin_security_audit;
mod admission_recovery;
mod analytics;
mod analytics_buckets;
mod analytics_reset;
mod backup;
mod backup_export;
mod client_budgets;
mod client_keys;
mod connection;
mod control_plane;
mod execution;
mod execution_buffer;
mod health;
mod observability;
mod ops_events;
mod plugins;
mod pricing;
mod provider_accounts;
mod proxies;
mod proxy_mutations;
mod query_budget;
mod retention;
mod runtime_settings;
mod schema_integrity;
mod snapshot;
mod snapshots;
mod usage_data;
mod usage_paging;

static TEST_MIGRATOR: std::sync::LazyLock<sqlx::migrate::Migrator> =
    std::sync::LazyLock::new(|| {
        let mut migrator = sqlx::migrate!("../../migrations");
        // 每个夹具独占 UUID schema，迁移及其记录不共享对象，无需数据库级迁移锁
        migrator.set_locking(false);
        migrator
    });

pub(super) struct TestDatabase {
    admin: PgPool,
    pub(super) pool: PgPool,
    schema: String,
}

pub(super) fn observability_query_budget() -> ObservabilityQueryBudget {
    ObservabilityQueryBudget::try_new(4, Duration::from_secs(1), Duration::from_secs(10))
        .expect("valid test observability query budget")
}

pub(super) fn execution_store(pool: &PgPool) -> gateway_store::postgres::PgExecutionStore {
    gateway_store::postgres::PgExecutionStore::new(pool.clone(), observability_query_budget())
}

pub(super) fn observability_repository(pool: &PgPool) -> PgObservabilityRepository {
    PgObservabilityRepository::new(pool.clone(), None, observability_query_budget())
}

pub(super) fn admin_observability_store(pool: &PgPool) -> PgAdminObservabilityStore {
    PgAdminObservabilityStore::new(pool.clone(), None, observability_query_budget())
}

pub(super) fn admin_account_store(pool: &PgPool) -> PgAdminAccountStore {
    PgAdminAccountStore::new(pool.clone(), None, observability_query_budget())
}

impl TestDatabase {
    pub(super) async fn create(label: &str) -> Option<Self> {
        let database_url = crate::support::test_env("CPR_TEST_DATABASE_URL")?;
        // UUID 放在前面，长标签被 PostgreSQL 截断时仍保留完整隔离标识
        let schema = format!("cpr_store_{}_{label}", Uuid::new_v4().simple());
        // 临时 schema 验证事务可见性与回滚，不模拟 PostgreSQL 掉电恢复
        // 仅这些测试连接异步刷 WAL，保持服务端配置和生产连接行为不变
        let options = PgConnectOptions::from_str(&database_url)
            .expect("parse test PostgreSQL URL")
            .options([("synchronous_commit", "off")]);
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .expect("connect test PostgreSQL");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("create schema \"{schema}\"")))
            .execute(&admin)
            .await
            .expect("create test schema");
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await
            .expect("connect isolated test schema");
        TEST_MIGRATOR
            .run(&pool)
            .await
            .expect("apply test migrations");
        // 功能测试从统一版本基线验证递增与回滚，不依赖数据迁移累计的版本
        sqlx::query(
            "update runtime_settings
             set config_revision = 1, settings_revision = 1, account_error_protection_revision = 1
             where id = 1",
        )
        .execute(&pool)
        .await
        .expect("initialize test runtime settings revisions");
        Some(Self {
            admin,
            pool,
            schema,
        })
    }

    pub(super) async fn with_bundle(
        name: &str,
    ) -> Option<(TestDatabase, gateway_store::StoreBundle)> {
        let redis_url = crate::support::test_env("CPR_TEST_REDIS_URL")?;
        let database = Self::create(name).await?;
        let mut database_url = url::Url::parse(
            &crate::support::test_env("CPR_TEST_DATABASE_URL").expect("test database URL"),
        )
        .unwrap();
        database_url
            .query_pairs_mut()
            .append_pair("options", &format!("-csearch_path={}", database.schema));
        let mut config: gateway_store::StoreConfig = serde_json::from_value(serde_json::json!({
            "database":crate::support::config_connection(database_url),
            "redis":crate::support::config_connection(url::Url::parse(&redis_url).unwrap()),
        }))
        .unwrap();
        let runtime = tempfile::tempdir().unwrap();
        config.resolve_and_validate(runtime.path()).unwrap();
        let bundle = gateway_store::initialize(config).await.unwrap();
        Some((database, bundle))
    }

    pub(super) async fn close(self) {
        self.pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "drop schema \"{}\" cascade",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .expect("drop test schema");
        self.admin.close().await;
    }
}

/// 领域合同测试显式等待后台投影，异步一致性测试直接控制 Worker
pub(super) async fn drain_analytics(pool: &PgPool) {
    let worker = gateway_store::postgres::PgRequestAnalyticsRepository::new(
        pool.clone(),
        observability_query_budget(),
    )
    .with_billing_projector(std::sync::Arc::new(TestBillingProjector));
    for _ in 0..100 {
        worker
            .maintain(1000)
            .await
            .expect("maintain test analytics");
        let status = worker.status().await.expect("test analytics status");
        if !status.building && status.pending_requests == 0 && status.pending_buckets == 0 {
            return;
        }
    }
    panic!("test analytics did not converge");
}

struct TestBillingProjector;

impl gateway_admin::ports::store::UsageBillingProjector for TestBillingProjector {
    fn project(
        &self,
        fact: &gateway_admin::model::observability::UsageCalculatedBillingFact,
    ) -> Result<
        gateway_admin::model::observability::UsageBillingProjection,
        gateway_admin::model::AdminError,
    > {
        Ok(
            gateway_admin::model::observability::UsageBillingProjection {
                standard_amount: Some(fact.total.amount.clone()),
                no_cache_amount: Some(fact.total.amount.clone()),
            },
        )
    }
}
