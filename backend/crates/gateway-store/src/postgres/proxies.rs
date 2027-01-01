//! 命名代理持有认证信息，内置账号保留解析后的 URL，插件账号只引用代理 ID

use gateway_admin::model::audit::MutationAuditOperation;
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use async_trait::async_trait;
use gateway_admin::{
    model::{
        BatchResult, MutationContext, Revision as AdminRevision,
        account_groups::{AccountGroupColor, AccountGroupRef},
        proxies::*,
    },
    ports::{
        proxy::{PROXY_BUSY, ProxyImportGuard, ProxyImportReservation, ProxyStore},
        store::{AdminStoreError, AdminStoreResult, DeleteResults},
    },
};
use gateway_core::{
    account::{OutboundProxy, ProviderAccountId},
    routing::AccountGroupId,
};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row as _, Transaction, postgres::PgRow};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::{append_admin_audit_event_in_transaction, bump_config_revision_in_transaction};
use crate::{
    ConflictKind, Revision, StoreError, StoreResult, admin_revision, admin_store_error,
    mutation_audit, postgres_unavailable,
};

const ENTITY: &str = "outbound proxy";
const SELECT: &str = "select p.*,
    (select count(*) from builtin_provider_accounts a where a.outbound_proxy_id = p.id) as account_count
    from outbound_proxies p";

#[derive(Clone)]
pub struct PgProxyRepository {
    pool: PgPool,
    import_slots: Arc<Semaphore>,
}

impl PgProxyRepository {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            import_slots: Arc::new(Semaphore::new(4)),
        }
    }
}

struct PgProxyImportGuard {
    // 独立会话持有咨询锁，避免空闲事务超时，也不给提交事务占用的连接池制造死锁
    // 每个仓储最多增加四个会话；取消请求或进程退出时，关闭连接会自动释放锁
    _connection: PgConnection,
    _slot: OwnedSemaphorePermit,
}

impl ProxyImportGuard for PgProxyImportGuard {}

async fn exclude_active_imports(
    transaction: &mut Transaction<'_, Postgres>,
    id: &str,
) -> StoreResult<()> {
    let acquired: bool =
        sqlx::query_scalar("select pg_try_advisory_xact_lock(hashtextextended($1, 739219))")
            .bind(id)
            .fetch_one(&mut **transaction)
            .await
            .map_err(unavailable)?;
    if !acquired {
        return Err(conflict(id));
    }
    Ok(())
}

fn store_error(error: StoreError) -> AdminStoreError {
    admin_store_error(ENTITY, error)
}
fn unavailable(source: impl std::error::Error + Send + Sync + 'static) -> StoreError {
    postgres_unavailable("outbound proxy operation", source)
}
fn conflict(id: &str) -> StoreError {
    StoreError::Conflict {
        source: None,
        entity: ENTITY,
        id: id.to_owned(),
        kind: ConflictKind::InvalidTransition,
    }
}

fn invalid() -> StoreError {
    StoreError::InvalidData {
        source: None,
        entity: ENTITY,
        message: "invalid proxy record".to_owned(),
    }
}

fn record(row: PgRow) -> StoreResult<ProxyRecord> {
    let success: Option<bool> = row
        .try_get("last_test_success")
        .map_err(|source| invalid().with_source(source))?;
    let ip: Option<String> = row
        .try_get("last_test_ip")
        .map_err(|source| invalid().with_source(source))?;
    let ipv4: Option<String> = row
        .try_get("last_test_ipv4")
        .map_err(|source| invalid().with_source(source))?;
    let ipv6: Option<String> = row
        .try_get("last_test_ipv6")
        .map_err(|source| invalid().with_source(source))?;
    let latency: Option<i64> = row
        .try_get("last_test_latency_ms")
        .map_err(|source| invalid().with_source(source))?;
    Ok(ProxyRecord {
        enabled: row
            .try_get("enabled")
            .map_err(|source| invalid().with_source(source))?,
        disabled_policy: ProxyDisabledPolicy::parse(
            row.try_get::<&str, _>("disabled_policy")
                .map_err(|source| invalid().with_source(source))?,
        )
        .ok_or_else(invalid)?,
        auto_location: row
            .try_get("auto_location")
            .map_err(|source| invalid().with_source(source))?,
        detected_location: detected_location_from_row(&row)?,
        location: location_from_row(&row)?,
        id: row
            .try_get("id")
            .map_err(|source| invalid().with_source(source))?,
        name: row
            .try_get("name")
            .map_err(|source| invalid().with_source(source))?,
        proxy: OutboundProxy::parse(
            &row.try_get::<String, _>("proxy_url")
                .map_err(|source| invalid().with_source(source))?,
        )
        .map_err(|source| invalid().with_source(source))?
        .with_max_websocket_connections(
            u32::try_from(
                row.try_get::<i64, _>("max_websocket_connections")
                    .map_err(|source| invalid().with_source(source))?,
            )
            .map_err(|source| invalid().with_source(source))?,
        ),
        revision: AdminRevision::new(
            u64::try_from(
                row.try_get::<i64, _>("revision")
                    .map_err(|source| invalid().with_source(source))?,
            )
            .map_err(|source| invalid().with_source(source))?,
        )
        .map_err(|source| invalid().with_source(source))?,
        account_count: u64::try_from(
            row.try_get::<i64, _>("account_count")
                .map_err(|source| invalid().with_source(source))?,
        )
        .map_err(|source| invalid().with_source(source))?,
        last_test_at: row
            .try_get("last_test_at")
            .map_err(|source| invalid().with_source(source))?,
        last_test: success
            .map(|success| -> StoreResult<_> {
                Ok(ProxyTestResult {
                    location: row
                        .try_get::<sqlx::types::Json<ProxyLocationDetection>, _>(
                            "last_location_detection_json",
                        )
                        .map_err(|source| invalid().with_source(source))?
                        .0,
                    success,
                    latency_ms: u64::try_from(latency.ok_or_else(invalid)?)
                        .map_err(|source| invalid().with_source(source))?,
                    exit_ip: ip
                        .map(|ip| ip.parse().map_err(|source| invalid().with_source(source)))
                        .transpose()?,
                    exit_ipv4: ipv4
                        .map(|ip| ip.parse().map_err(|source| invalid().with_source(source)))
                        .transpose()?,
                    exit_ipv6: ipv6
                        .map(|ip| ip.parse().map_err(|source| invalid().with_source(source)))
                        .transpose()?,
                    message: row
                        .try_get::<Option<String>, _>("last_test_message")
                        .map_err(|source| invalid().with_source(source))?
                        .unwrap_or_default(),
                })
            })
            .transpose()?,
        created_at: row
            .try_get("created_at")
            .map_err(|source| invalid().with_source(source))?,
        updated_at: row
            .try_get("updated_at")
            .map_err(|source| invalid().with_source(source))?,
    })
}

pub(crate) fn location_from_row(
    row: &PgRow,
) -> StoreResult<Option<gateway_core::account::RequestLocation>> {
    let country: Option<String> = row
        .try_get("location_country")
        .map_err(|source| invalid().with_source(source))?;
    country
        .map(|country| {
            gateway_core::account::RequestLocation {
                country,
                region: row
                    .try_get("location_region")
                    .map_err(|source| invalid().with_source(source))?,
                city: row
                    .try_get("location_city")
                    .map_err(|source| invalid().with_source(source))?,
                timezone: row
                    .try_get::<String, _>("location_timezone")
                    .map_err(|source| invalid().with_source(source))?
                    .parse()
                    .map_err(|source| invalid().with_source(source))?,
            }
            .normalized()
            .map_err(|source| invalid().with_source(source))
        })
        .transpose()
}

pub(super) fn detected_location_from_row(
    row: &PgRow,
) -> StoreResult<Option<DetectedProxyLocation>> {
    let detected = row
        .try_get::<Option<sqlx::types::Json<DetectedProxyLocation>>, _>("detected_location_json")
        .map_err(|source| invalid().with_source(source))?
        .map(|value| value.0);
    if let Some(value) = &detected {
        value
            .location
            .validate()
            .map_err(|source| invalid().with_source(source))?;
    }
    Ok(detected)
}

pub(crate) fn effective_location_from_row(
    row: &PgRow,
) -> StoreResult<Option<gateway_core::account::RequestLocation>> {
    if row
        .try_get::<Option<bool>, _>("auto_location")
        .map_err(|source| invalid().with_source(source))?
        .unwrap_or(false)
    {
        Ok(detected_location_from_row(row)?.map(|value| value.location))
    } else {
        location_from_row(row)
    }
}

async fn transaction_record(
    transaction: &mut Transaction<'_, Postgres>,
    id: &str,
) -> StoreResult<ProxyRecord> {
    let mut builder = QueryBuilder::<Postgres>::new(SELECT);
    builder
        .push(" where p.id = ")
        .push_bind(id)
        .push(" for update of p");
    let row = builder
        .build()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| conflict(id))?;
    record(row)
}

async fn save_test(
    transaction: &mut Transaction<'_, Postgres>,
    current: &ProxyRecord,
    result: ProxyTestResult,
) -> StoreResult<()> {
    let detected = current.detected_location_after_test(&result);
    if let Some(value) = &detected {
        value
            .location
            .validate()
            .map_err(|source| invalid().with_source(source))?;
    }
    sqlx::query("update outbound_proxies set last_test_at = now(), last_test_success = $2, last_test_latency_ms = $3,
        last_test_ip = $4, last_test_ipv4 = $5, last_test_ipv6 = $6, last_test_message = $7,
        last_location_detection_json = $8, detected_location_json = $9 where id = $1")
        .bind(&current.id).bind(result.success).bind(i64::try_from(result.latency_ms).map_err(|source| invalid().with_source(source))?)
        .bind(result.exit_ip.map(|ip| ip.to_string())).bind(result.exit_ipv4.map(|ip| ip.to_string()))
        .bind(result.exit_ipv6.map(|ip| ip.to_string())).bind(result.message)
        .bind(sqlx::types::Json(result.location)).bind(detected.map(sqlx::types::Json))
        .execute(&mut **transaction).await.map_err(unavailable)?;
    Ok(())
}

async fn save_location(
    transaction: &mut Transaction<'_, Postgres>,
    id: &str,
    location: Option<&gateway_core::account::RequestLocation>,
) -> StoreResult<()> {
    if let Some(location) = location {
        location
            .validate()
            .map_err(|source| invalid().with_source(source))?;
    }
    sqlx::query("update outbound_proxies set location_country = $2, location_region = $3, location_city = $4, location_timezone = $5 where id = $1")
        .bind(id)
        .bind(location.map(|value| value.country.as_str()))
        .bind(location.map(|value| value.region.trim()))
        .bind(location.map(|value| value.city.trim()))
        .bind(location.map(|value| value.timezone.name()))
        .execute(&mut **transaction).await.map_err(unavailable)?;
    Ok(())
}

async fn lock_url(
    transaction: &mut Transaction<'_, Postgres>,
    proxy: &OutboundProxy,
) -> StoreResult<()> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 739218))")
        .bind(proxy.expose_url())
        .execute(&mut **transaction)
        .await
        .map_err(unavailable)?;
    Ok(())
}

/// 按 URL 复用代理条目，与账号导入或代理创建共用事务
pub(crate) async fn ensure_proxy_for_url(
    transaction: &mut Transaction<'_, Postgres>,
    proxy: &OutboundProxy,
    name: Option<&str>,
) -> StoreResult<(String, bool)> {
    lock_url(transaction, proxy).await?;
    if let Some(id) = sqlx::query_scalar::<_, String>("select id from outbound_proxies where proxy_url = $1 order by created_at, id limit 1 for share")
        .bind(proxy.expose_url()).fetch_optional(&mut **transaction).await.map_err(unavailable)? {
        return Ok((id, false));
    }
    let id = format!("proxy_{}", uuid::Uuid::now_v7().simple());
    let generated_name = format!("Imported proxy {}", &id[id.len() - 8..]);
    sqlx::query("insert into outbound_proxies (id, name, proxy_url) values ($1, $2, $3)")
        .bind(&id)
        .bind(name.unwrap_or(&generated_name))
        .bind(proxy.expose_url())
        .execute(&mut **transaction)
        .await
        .map_err(unavailable)?;
    Ok((id, true))
}

pub(crate) async fn resolve_proxy_selection(
    transaction: &mut Transaction<'_, Postgres>,
    selection: &AccountProxySelection,
) -> StoreResult<(Option<String>, Option<OutboundProxy>)> {
    match selection {
        AccountProxySelection::Direct => Ok((None, None)),
        AccountProxySelection::Saved(id) => {
            let (value, enabled, limit): (String, bool, i64) = sqlx::query_as(
                "select proxy_url, enabled, max_websocket_connections from outbound_proxies where id = $1 for share",
            )
            .bind(id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(unavailable)?
            .ok_or_else(|| StoreError::NotFound {
                source: None,
                entity: ENTITY,
                id: id.clone(),
            })?;
            if !enabled {
                return Err(conflict(id));
            }
            Ok((
                Some(id.clone()),
                Some(
                    OutboundProxy::parse(&value)
                        .map_err(|source| invalid().with_source(source))?
                        .with_max_websocket_connections(
                            u32::try_from(limit).map_err(|source| invalid().with_source(source))?,
                        ),
                ),
            ))
        }
    }
}

async fn audit(
    transaction: &mut Transaction<'_, Postgres>,
    context: &MutationContext,
    action: MutationAuditOperation,
    id: &str,
    fields: &[&str],
    revision: Revision,
) -> StoreResult<()> {
    append_admin_audit_event_in_transaction(
        transaction,
        mutation_audit(
            context,
            action,
            id,
            fields.iter().map(|value| (*value).to_owned()).collect(),
        ),
        revision,
    )
    .await
}

#[async_trait]
impl ProxyStore for PgProxyRepository {
    async fn test_targets(&self) -> AdminStoreResult<ProxyTestTargets> {
        let (revision, targets) = sqlx::query_as::<_, (i64, sqlx::types::Json<Vec<ProxyTestTarget>>)>(
            "select proxy_test_targets_revision, proxy_test_targets from runtime_settings where id = 1"
        ).fetch_one(&self.pool).await.map_err(|source| store_error(unavailable(source)))?;
        Ok(ProxyTestTargets {
            revision: AdminRevision::new(revision.try_into().map_err(|_| store_error(invalid()))?)
                .map_err(|_| store_error(invalid()))?,
            targets: targets.0,
        })
    }

    async fn replace_test_targets(
        &self,
        settings: &ProxyTestTargets,
        context: &MutationContext,
    ) -> AdminStoreResult<AdminRevision> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        let revision = bump_config_revision_in_transaction(&mut transaction)
            .await
            .map_err(store_error)?;
        let updated = sqlx::query("update runtime_settings set proxy_test_targets = $1, proxy_test_targets_revision = $2 where id = 1 and proxy_test_targets_revision = $3")
            .bind(sqlx::types::Json(&settings.targets))
            .bind(i64::try_from(revision.get()).map_err(|_| store_error(invalid()))?)
            .bind(i64::try_from(settings.revision.get()).map_err(|_| store_error(invalid()))?)
            .execute(&mut *transaction).await.map_err(|source| store_error(unavailable(source)))?;
        if updated.rows_affected() == 0 {
            return Err(AdminStoreError::new(
                gateway_admin::ports::store::AdminStoreErrorKind::StaleRevision,
                "proxy test targets",
                "stale revision",
            ));
        }
        audit(
            &mut transaction,
            context,
            MutationAuditOperation::ProxyTestTargetsUpdate,
            "1",
            &["targets"],
            revision,
        )
        .await
        .map_err(store_error)?;
        transaction
            .commit()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        admin_revision(revision)
    }

    async fn remove_account(
        &self,
        proxy_id: &str,
        account_id: &ProviderAccountId,
        context: &MutationContext,
    ) -> AdminStoreResult<AdminRevision> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        let revision = bump_config_revision_in_transaction(&mut transaction)
            .await
            .map_err(store_error)?;
        // 在同一条更新中校验绑定，避免旧弹窗清除账号后来选择的其他代理
        let updated = sqlx::query(
            "update builtin_provider_accounts
             set outbound_proxy_id = null, outbound_proxy_url = null,
                 (provider_quota_json, quota_observed_at, quota_group_limited_until) = (select provider_quota_json, quota_observed_at, quota_group_limited_until where quota_paused),
                 updated_at = greatest(now(), updated_at)
             where id = $1 and outbound_proxy_id = $2",
        )
        .bind(account_id.as_str())
        .bind(proxy_id)
        .execute(&mut *transaction)
        .await
        .map_err(|source| store_error(unavailable(source)))?;
        if updated.rows_affected() != 1 {
            return Err(store_error(conflict(proxy_id)));
        }
        append_admin_audit_event_in_transaction(
            &mut transaction,
            mutation_audit(
                context,
                MutationAuditOperation::ProviderAccountUpdate,
                account_id.as_str(),
                vec!["outbound_proxy".to_owned()],
            ),
            revision,
        )
        .await
        .map_err(store_error)?;
        transaction
            .commit()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        admin_revision(revision)
    }

    async fn list_accounts(
        &self,
        query: ProxyAccountListQuery,
    ) -> AdminStoreResult<ProxyAccountPage> {
        if query.page == 0 {
            return Err(store_error(invalid()));
        }
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        // 数量和当前页共用只读快照，避免绑定变化使同一次响应的分页事实不一致
        sqlx::query("set transaction isolation level repeatable read, read only")
            .execute(&mut *transaction)
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        let total: i64 = sqlx::query_scalar(
            "select count(a.id) from outbound_proxies p
             left join builtin_provider_accounts a on a.outbound_proxy_id = p.id
                 and (strpos(lower(a.name), lower($2)) > 0
                      or strpos(lower(coalesce(a.email, '')), lower($2)) > 0)
             where p.id = $1 group by p.id",
        )
        .bind(&query.proxy_id)
        .bind(&query.search)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|source| store_error(unavailable(source)))?
        .ok_or_else(|| {
            store_error(StoreError::NotFound {
                source: None,
                entity: ENTITY,
                id: query.proxy_id.clone(),
            })
        })?;
        let mut items = sqlx::query(
            "select id, name, email, provider_kind, authentication_kind, plan_type, enabled, a.platform_icon as platform_icon from builtin_provider_accounts a
             where outbound_proxy_id = $1 and (strpos(lower(name), lower($2)) > 0
                 or strpos(lower(coalesce(email, '')), lower($2)) > 0)
             order by name, id limit $3 offset $4",
        )
        .bind(&query.proxy_id)
        .bind(&query.search)
        .bind(i64::from(query.page_size.get()))
        .bind(i64::from(query.page - 1) * i64::from(query.page_size.get()))
        .fetch_all(&mut *transaction)
        .await
        .map_err(|source| store_error(unavailable(source)))?
        .into_iter()
        .map(|row| {
            Ok(ProxyAccountRef {
                platform_icon: row.try_get("platform_icon").map_err(|source| invalid().with_source(source))?,
                upstream: None,
                id: row.try_get("id").map_err(|source| invalid().with_source(source))?,
                name: row.try_get("name").map_err(|source| invalid().with_source(source))?,
                email: row.try_get("email").map_err(|source| invalid().with_source(source))?,
                provider_kind: row.try_get("provider_kind").map_err(|source| invalid().with_source(source))?,
                authentication_kind: row.try_get("authentication_kind").map_err(|source| invalid().with_source(source))?,
                plan_type: row.try_get("plan_type").map_err(|source| invalid().with_source(source))?,
                plan_type_display: None,
                groups: Vec::new(),
                enabled: row.try_get("enabled").map_err(|source| invalid().with_source(source))?,
            })
        })
        .collect::<StoreResult<Vec<_>>>()
        .map_err(store_error)?;
        if !items.is_empty() {
            // 仅批量加载当前页的分组，并沿用同一快照，避免逐账号查询
            let account_ids: Vec<&str> = items.iter().map(|account| account.id.as_str()).collect();
            let rows = sqlx::query_as::<_, (String, String, String, String, bool)>(
                "select m.provider_account_id, g.id, g.name, g.color, g.enabled
                 from account_group_accounts m join account_groups g on g.id = m.account_group_id
                 where m.provider_account_id = any($1::text[])
                 order by m.provider_account_id, g.id",
            )
            .bind(&account_ids)
            .fetch_all(&mut *transaction)
            .await
            .map_err(|source| store_error(unavailable(source)))?;
            let mut groups = BTreeMap::<String, Vec<AccountGroupRef>>::new();
            for (account_id, group_id, name, color, enabled) in rows {
                groups.entry(account_id).or_default().push(AccountGroupRef {
                    id: AccountGroupId::new(group_id).map_err(|_| store_error(invalid()))?,
                    name,
                    color: AccountGroupColor::parse(&color)
                        .ok_or_else(|| store_error(invalid()))?,
                    enabled,
                });
            }
            for account in &mut items {
                account.groups = groups.remove(&account.id).unwrap_or_default();
            }
        }
        transaction
            .commit()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        Ok(ProxyAccountPage {
            items,
            total: u64::try_from(total).map_err(|_| store_error(invalid()))?,
            page: query.page,
            page_size: query.page_size.get(),
        })
    }

    async fn reserve_import(&self, id: &str) -> AdminStoreResult<ProxyImportReservation> {
        let slot = self
            .import_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| store_error(conflict(id)))?;
        let mut connection = self
            .pool
            .acquire()
            .await
            .map_err(|source| store_error(unavailable(source)))?
            .detach();
        let acquired: bool =
            sqlx::query_scalar("select pg_try_advisory_lock_shared(hashtextextended($1, 739219))")
                .bind(id)
                .fetch_one(&mut connection)
                .await
                .map_err(|source| store_error(unavailable(source)))?;
        if !acquired {
            return Err(store_error(conflict(id)));
        }
        let record = match self.get(id).await.and_then(|record| {
            if record.enabled {
                Ok(record)
            } else {
                Err(store_error(conflict(id)))
            }
        }) {
            Ok(record) => record,
            Err(error) => {
                // 拒绝预留时先等待数据库释放锁，避免连接关闭尚未生效就误挡后续代理操作
                sqlx::query("select pg_advisory_unlock_shared(hashtextextended($1, 739219))")
                    .bind(id)
                    .execute(&mut connection)
                    .await
                    .map_err(|source| store_error(unavailable(source)))?;
                return Err(error);
            }
        };
        Ok(ProxyImportReservation {
            binding: ImportProxyBinding {
                id: record.id,
                proxy: record.proxy,
            },
            guard: Box::new(PgProxyImportGuard {
                _connection: connection,
                _slot: slot,
            }),
        })
    }

    async fn list(&self, query: ProxyListQuery) -> AdminStoreResult<ProxyPage> {
        if query.page == 0 {
            return Err(store_error(invalid()));
        }
        let total: i64 = sqlx::query_scalar(
            "select count(*) from outbound_proxies where strpos(lower(name), lower($1)) > 0",
        )
        .bind(&query.search)
        .fetch_one(&self.pool)
        .await
        .map_err(|source| store_error(unavailable(source)))?;
        let mut builder = QueryBuilder::<Postgres>::new(SELECT);
        builder
            .push(" where strpos(lower(p.name), lower(")
            .push_bind(&query.search)
            .push(")) > 0 order by p.created_at desc, p.id limit ")
            .push_bind(i64::from(query.page_size.get()))
            .push(" offset ")
            .push_bind(i64::from(query.page - 1) * i64::from(query.page_size.get()));
        let items = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|source| store_error(unavailable(source)))?
            .into_iter()
            .map(record)
            .collect::<StoreResult<Vec<_>>>()
            .map_err(store_error)?;
        Ok(ProxyPage {
            items,
            total: u64::try_from(total).map_err(|_| store_error(invalid()))?,
            page: query.page,
            page_size: query.page_size.get(),
        })
    }

    async fn get(&self, id: &str) -> AdminStoreResult<ProxyRecord> {
        let mut builder = QueryBuilder::<Postgres>::new(SELECT);
        builder.push(" where p.id = ").push_bind(id);
        let row = builder
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|source| store_error(unavailable(source)))?
            .ok_or_else(|| {
                store_error(StoreError::NotFound {
                    source: None,
                    entity: ENTITY,
                    id: id.to_owned(),
                })
            })?;
        record(row).map_err(store_error)
    }

    async fn create(
        &self,
        commands: Vec<NewProxy>,
        context: &MutationContext,
    ) -> AdminStoreResult<Vec<AdminStoreResult<ProxyMutation>>> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        let revision = bump_config_revision_in_transaction(&mut transaction)
            .await
            .map_err(store_error)?;
        let committed = admin_revision(revision)?;
        // 与导入和编辑共用 URL 锁，等待后重新读取占用状态。同批同地址只创建第一项。
        let urls: Vec<_> = commands
            .iter()
            .map(|command| command.proxy.expose_url())
            .collect();
        sqlx::query(
            "select pg_advisory_xact_lock(hashtextextended(url, 739218))
                     from (select distinct url from unnest($1::text[]) u(url) order by url) input",
        )
        .bind(&urls)
        .execute(&mut *transaction)
        .await
        .map_err(|source| store_error(unavailable(source)))?;
        let mut seen = sqlx::query_scalar::<_, String>(
            "select proxy_url from outbound_proxies where proxy_url = any($1)",
        )
        .bind(&urls)
        .fetch_all(&mut *transaction)
        .await
        .map_err(|source| store_error(unavailable(source)))?
        .into_iter()
        .collect::<HashSet<_>>();
        let mut results = Vec::with_capacity(commands.len());
        let mut pending = Vec::new();
        for command in &commands {
            if !seen.insert(command.proxy.expose_url().to_owned()) {
                results.push(Err(store_error(conflict("proxy"))));
                continue;
            }
            let id = format!("proxy_{}", uuid::Uuid::now_v7().simple());
            let test = command.test.as_ref();
            let detected = test.and_then(|test| test.detected_location(None));
            for location in command
                .location
                .iter()
                .chain(detected.iter().map(|value| &value.location))
            {
                location
                    .validate()
                    .map_err(|source| store_error(invalid().with_source(source)))?;
            }
            let latency = test
                .map(|value| i64::try_from(value.latency_ms))
                .transpose()
                .map_err(|source| store_error(invalid().with_source(source)))?;
            results.push(Ok(id.clone()));
            pending.push((id, command, detected, latency));
        }
        let mut events = Vec::with_capacity(pending.len());
        let mut records = BTreeMap::new();
        if !pending.is_empty() {
            let mut sql = QueryBuilder::<Postgres>::new(
                "insert into outbound_proxies (
                    id, name, proxy_url, auto_location, max_websocket_connections,
                    location_country, location_region, location_city, location_timezone,
                    last_test_at, last_test_success, last_test_latency_ms, last_test_ip,
                    last_test_ipv4, last_test_ipv6, last_test_message,
                    last_location_detection_json, detected_location_json
                ) ",
            );
            sql.push_values(&pending, |mut row, (id, command, detected, latency)| {
                let location = command.location.as_ref();
                let test = command.test.as_ref();
                row.push_bind(id)
                    .push_bind(&command.name)
                    .push_bind(command.proxy.expose_url())
                    .push_bind(command.auto_location)
                    .push_bind(i64::from(command.proxy.max_websocket_connections()))
                    .push_bind(location.map(|v| v.country.as_str()))
                    .push_bind(location.map(|v| v.region.trim()))
                    .push_bind(location.map(|v| v.city.trim()))
                    .push_bind(location.map(|v| v.timezone.name()))
                    .push_bind(test.map(|_| chrono::Utc::now()))
                    .push_bind(test.map(|v| v.success))
                    .push_bind(latency)
                    .push_bind(test.and_then(|v| v.exit_ip).map(|ip| ip.to_string()))
                    .push_bind(test.and_then(|v| v.exit_ipv4).map(|ip| ip.to_string()))
                    .push_bind(test.and_then(|v| v.exit_ipv6).map(|ip| ip.to_string()))
                    .push_bind(test.map(|v| v.message.as_str()))
                    .push_bind(sqlx::types::Json(
                        test.map(|v| &v.location)
                            .unwrap_or(&ProxyLocationDetection::NotRequested),
                    ))
                    .push_bind(detected.as_ref().map(sqlx::types::Json));
            });
            let rows = sql
                .push(" returning *, 0::bigint as account_count")
                .build()
                .persistent(false)
                .fetch_all(&mut *transaction)
                .await
                .map_err(|source| store_error(unavailable(source)))?;
            for row in rows {
                let created = record(row).map_err(store_error)?;
                events.push(mutation_audit(
                    context,
                    MutationAuditOperation::OutboundProxyCreate,
                    &created.id,
                    [
                        "name",
                        "proxy_url",
                        "location",
                        "auto_location",
                        "max_websocket_connections",
                    ]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                ));
                records.insert(created.id.clone(), created);
            }
        }
        let results = results
            .into_iter()
            .map(|result| match result {
                Ok(id) => {
                    let record = records.remove(&id).ok_or_else(|| store_error(invalid()))?;
                    Ok(Ok(ProxyMutation {
                        config_revision: committed,
                        record,
                    }))
                }
                Err(error) => Ok(Err(error)),
            })
            .collect::<AdminStoreResult<Vec<_>>>()?;
        super::commit_audited_batch(transaction, revision, events)
            .await
            .map_err(store_error)?;
        Ok(results)
    }

    async fn update(
        &self,
        command: UpdateProxy,
        context: &MutationContext,
    ) -> AdminStoreResult<ProxyMutation> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        exclude_active_imports(&mut transaction, &command.id)
            .await
            .map_err(store_error)?;
        let revision = bump_config_revision_in_transaction(&mut transaction)
            .await
            .map_err(store_error)?;
        if let Some(proxy) = &command.proxy {
            lock_url(&mut transaction, proxy)
                .await
                .map_err(store_error)?;
            let duplicate: bool = sqlx::query_scalar(
                "select exists(select 1 from outbound_proxies where proxy_url = $1 and id <> $2)",
            )
            .bind(proxy.expose_url())
            .bind(&command.id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(|source| store_error(unavailable(source)))?;
            if duplicate {
                return Err(store_error(conflict(&command.id)));
            }
        }
        // 暂停与恢复使用同一代理，只有切换部署默认出口或更换 URL 才会使原额度缓存失效
        let disabled_policy = command.disabled_policy.map(ProxyDisabledPolicy::as_str);
        let default_egress_changed: bool = sqlx::query_scalar(
            "select (not enabled and disabled_policy = 'deployment_default')
                 <> (not coalesce($2, enabled) and coalesce($3, disabled_policy) = 'deployment_default')
             from outbound_proxies where id = $1 for update",
        )
        .bind(&command.id)
        .bind(command.enabled)
        .bind(disabled_policy)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|source| store_error(unavailable(source)))?
        .unwrap_or(false);
        let changed = sqlx::query(
            "update outbound_proxies set name = $3, proxy_url = coalesce($4, proxy_url), revision = revision + 1, updated_at = now(),
             auto_location = coalesce($5, auto_location), enabled = coalesce($6, enabled), max_websocket_connections = coalesce($7, max_websocket_connections),
             disabled_policy = coalesce($8, disabled_policy),
             detected_location_json = case when ($4 is not null and $4 <> proxy_url) or ($5 is not null and $5 <> auto_location) then null else detected_location_json end,
             last_location_detection_json = case when ($4 is not null and $4 <> proxy_url) or ($5 is not null and $5 <> auto_location) then '{\"status\":\"notRequested\"}'::jsonb else last_location_detection_json end,
             last_test_at = case when $4 is not null and $4 <> proxy_url then null else last_test_at end,
             last_test_success = case when $4 is not null and $4 <> proxy_url then null else last_test_success end,
             last_test_latency_ms = case when $4 is not null and $4 <> proxy_url then null else last_test_latency_ms end,
             last_test_ip = case when $4 is not null and $4 <> proxy_url then null else last_test_ip end,
             last_test_ipv4 = case when $4 is not null and $4 <> proxy_url then null else last_test_ipv4 end,
             last_test_ipv6 = case when $4 is not null and $4 <> proxy_url then null else last_test_ipv6 end,
             last_test_message = case when $4 is not null and $4 <> proxy_url then null else last_test_message end
             where id = $1 and revision = $2")
            .bind(&command.id).bind(i64::try_from(command.revision.get()).map_err(|_| store_error(invalid()))?)
            .bind(&command.name).bind(command.proxy.as_ref().map(OutboundProxy::expose_url)).bind(command.auto_location)
            .bind(command.enabled).bind(command.max_websocket_connections.map(i64::from)).bind(disabled_policy)
            .execute(&mut *transaction).await.map_err(|source| store_error(unavailable(source)))?;
        if changed.rows_affected() != 1 {
            // 返回版本冲突前释放事务锁，避免误挡紧接着的导入预留
            let error = match transaction.rollback().await {
                Ok(()) => conflict(&command.id),
                Err(cleanup) => conflict(&command.id).with_cleanup(cleanup),
            };
            return Err(store_error(error));
        }
        if let Some(location) = &command.location {
            save_location(&mut transaction, &command.id, location.as_ref())
                .await
                .map_err(store_error)?;
        }
        if let Some(test) = command.test {
            let current = transaction_record(&mut transaction, &command.id)
                .await
                .map_err(store_error)?;
            save_test(&mut transaction, &current, test)
                .await
                .map_err(store_error)?;
        }
        sqlx::query("update builtin_provider_accounts a set outbound_proxy_url = p.proxy_url,
            (provider_quota_json, quota_observed_at, quota_group_limited_until) = (select a.provider_quota_json, a.quota_observed_at, a.quota_group_limited_until where a.quota_paused),
            updated_at = case when a.outbound_proxy_url is distinct from p.proxy_url or a.provider_quota_json is not null
                then greatest(now(), a.updated_at) else a.updated_at end
            from outbound_proxies p where p.id = $1 and a.outbound_proxy_id = p.id and (a.outbound_proxy_url is distinct from p.proxy_url or $2)")
            .bind(&command.id).bind(default_egress_changed).execute(&mut *transaction).await.map_err(|source| store_error(unavailable(source)))?;
        audit(
            &mut transaction,
            context,
            MutationAuditOperation::OutboundProxyUpdate,
            &command.id,
            &[
                "name",
                "proxy_url",
                "location",
                "auto_location",
                "enabled",
                "disabled_policy",
                "max_websocket_connections",
            ],
            revision,
        )
        .await
        .map_err(store_error)?;
        transaction
            .commit()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        Ok(ProxyMutation {
            config_revision: admin_revision(revision)?,
            record: self.get(&command.id).await?,
        })
    }

    async fn delete(
        &self,
        commands: Vec<DeleteProxy>,
        context: &MutationContext,
    ) -> AdminStoreResult<DeleteResults> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        let ids: Vec<_> = commands.iter().map(|command| command.id.as_str()).collect();
        // 保持与编辑相同的锁顺序。正在导入的代理单独报冲突，不能阻塞其他代理。
        let available: Vec<String> = sqlx::query_scalar(
            "select id from unnest($1::text[]) p(id)
             where pg_try_advisory_xact_lock(hashtextextended(id, 739219))",
        )
        .bind(ids)
        .fetch_all(&mut *transaction)
        .await
        .map_err(|source| store_error(unavailable(source)))?;
        let revision = bump_config_revision_in_transaction(&mut transaction)
            .await
            .map_err(store_error)?;
        let committed = admin_revision(revision)?;
        let locked = sqlx::query_as::<_, (String, i64)>(
            "select id, revision from outbound_proxies where id = any($1) order by id for update",
        )
        .bind(&available)
        .fetch_all(&mut *transaction)
        .await
        .map_err(|source| store_error(unavailable(source)))?
        .into_iter()
        .collect::<BTreeMap<_, _>>();
        // 锁定后用新快照检查等待期间提交的外键引用，冲突项的账号绑定保持原样。
        let references = super::plugins::proxy_references(&mut transaction, &available)
            .await
            .map_err(store_error)?;
        let available = available.into_iter().collect::<HashSet<_>>();
        let mut deleted = Vec::new();
        let mut results = Vec::with_capacity(commands.len());
        for command in commands {
            let id = command.id;
            let result = if !available.contains(&id) {
                Err(admin_store_error(PROXY_BUSY, conflict(&id)))
            } else if locked
                .get(&id)
                .is_none_or(|value| value.cast_unsigned() != command.revision.get())
            {
                Err(store_error(conflict(&id)))
            } else if let Some(reference) = references.get(&id) {
                Err(store_error(StoreError::Conflict {
                    source: None,
                    entity: ENTITY,
                    id,
                    kind: ConflictKind::ReferencedBy(reference),
                }))
            } else {
                deleted.push(id);
                Ok(committed)
            };
            results.push(BatchResult::Completed(result));
        }
        let mut events = Vec::new();
        if !deleted.is_empty() {
            let account_ids: Vec<String> = sqlx::query_scalar(
                "update builtin_provider_accounts set outbound_proxy_id = null, outbound_proxy_url = null,
                 (provider_quota_json, quota_observed_at, quota_group_limited_until) = (select provider_quota_json, quota_observed_at, quota_group_limited_until where quota_paused),
                 updated_at = greatest(now(), updated_at) where outbound_proxy_id = any($1) returning id",
            )
            .bind(&deleted)
            .fetch_all(&mut *transaction)
            .await
            .map_err(|source| store_error(unavailable(source)))?;
            let affected = sqlx::query("delete from outbound_proxies where id = any($1)")
                .bind(&deleted)
                .execute(&mut *transaction)
                .await
                .map_err(|source| store_error(unavailable(source)))?;
            if affected.rows_affected() != deleted.len() as u64 {
                return Err(store_error(invalid()));
            }
            events.extend(account_ids.iter().map(|id| {
                mutation_audit(
                    context,
                    MutationAuditOperation::ProviderAccountUpdate,
                    id,
                    vec!["outbound_proxy".to_owned()],
                )
            }));
            events.extend(deleted.iter().map(|id| {
                mutation_audit(
                    context,
                    MutationAuditOperation::OutboundProxyDelete,
                    id,
                    Vec::new(),
                )
            }));
        }
        super::commit_audited_batch(transaction, revision, events)
            .await
            .map_err(store_error)?;
        Ok(results)
    }

    async fn record_test(
        &self,
        id: &str,
        revision: AdminRevision,
        result: ProxyTestResult,
        context: &MutationContext,
    ) -> AdminStoreResult<ProxyMutation> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        exclude_active_imports(&mut transaction, id)
            .await
            .map_err(store_error)?;
        // 与配置编辑保持一致的锁顺序，检测结果只有生效位置变化时才推进全局版本
        let config_revision: i64 = sqlx::query_scalar(
            "select config_revision from runtime_settings where id = 1 for update",
        )
        .fetch_one(&mut *transaction)
        .await
        .map_err(|source| store_error(unavailable(source)))?;
        let current = transaction_record(&mut transaction, id)
            .await
            .map_err(store_error)?;
        if current.revision != revision {
            // Drop 只排队回滚，返回冲突前需释放事务锁，避免误挡紧接着的编辑
            let error = match transaction.rollback().await {
                Ok(()) => conflict(id),
                Err(cleanup) => conflict(id).with_cleanup(cleanup),
            };
            return Err(store_error(error));
        }
        save_test(&mut transaction, &current, result)
            .await
            .map_err(store_error)?;
        if current.auto_location {
            sqlx::query("update outbound_proxies set revision = revision + 1, updated_at = now() where id = $1")
                .bind(id).execute(&mut *transaction).await.map_err(|source| store_error(unavailable(source)))?;
        }
        let updated = transaction_record(&mut transaction, id)
            .await
            .map_err(store_error)?;
        let revision = if current.effective_location() != updated.effective_location() {
            bump_config_revision_in_transaction(&mut transaction)
                .await
                .map_err(store_error)?
        } else {
            Revision::new(u64::try_from(config_revision).map_err(|_| store_error(invalid()))?)
                .map_err(store_error)?
        };
        audit(
            &mut transaction,
            context,
            MutationAuditOperation::OutboundProxyTest,
            id,
            &["last_test", "detected_location"],
            revision,
        )
        .await
        .map_err(store_error)?;
        transaction
            .commit()
            .await
            .map_err(|source| store_error(unavailable(source)))?;
        Ok(ProxyMutation {
            config_revision: admin_revision(revision)?,
            record: updated,
        })
    }
}
