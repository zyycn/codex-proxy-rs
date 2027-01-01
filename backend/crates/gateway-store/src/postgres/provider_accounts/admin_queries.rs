//! 管理账号目录的数据库分页 read model

use super::*;
use gateway_admin::model::proxies::AccountProxySummary;
use gateway_admin::ports::provider::{AccountPlan, AccountPlanSort};

pub(crate) struct AdminAccountRow {
    pub(crate) summary: ProviderAccountSummary,
    pub(crate) platform_icon: Option<String>,
    pub(crate) outbound_proxy_summary: Option<AccountProxySummary>,
}

pub(crate) struct AdminAccountPageRows {
    pub(crate) config_revision: AdminRevision,
    pub(crate) default_concurrency: u64,
    pub(crate) accounts: Vec<AdminAccountRow>,
    pub(crate) total: u64,
    pub(crate) summary: AccountSummary,
}

pub(super) fn admin_account_row(row: sqlx::postgres::PgRow) -> StoreResult<AdminAccountRow> {
    Ok(AdminAccountRow {
        platform_icon: get(&row, "platform_icon")?,
        outbound_proxy_summary: account_proxy_summary(&row)?,
        summary: account_summary_from_row(row)?,
    })
}

fn account_proxy_summary(row: &sqlx::postgres::PgRow) -> StoreResult<Option<AccountProxySummary>> {
    let Some(name) = get(row, "proxy_name")? else {
        return Ok(None);
    };
    Ok(Some(AccountProxySummary {
        name,
        enabled: get(row, "outbound_proxy_enabled")?,
        detected_location: super::super::proxies::detected_location_from_row(row)?,
        last_test_success: get(row, "last_test_success")?,
        exit_ipv4: get(row, "last_test_ipv4")?,
        exit_ipv6: get(row, "last_test_ipv6")?,
        location_status: get(row, "location_status")?,
    }))
}

// 目录筛选同时用于普通分页和需要额外事实的排序，分页前按相同条件确定集合
const DIRECTORY_CTES: &str = "
with account_statuses as (
  select a.id, a.provider_kind, a.name, a.email, a.upstream_account_id, a.outbound_proxy_id, a.created_at, a.access_token_expires_at,
         case
           when not a.enabled then 'disabled'
           when a.credential_state <> 'ready'
             or a.access_token_expires_at <= $2 then 'error'
           when a.quota_access_state = 'exhausted'
             and (a.quota_exhaustion_deadline is null or a.quota_exhaustion_deadline > $2) then 'quota_exhausted'
           when a.quota_group_limited_until > $2 or a.id = any($1::text[]) or exists (
             select 1 from unnest($8::text[], $9::bigint[]) as limits(account_id, revision)
              where limits.account_id = a.id and limits.revision = a.credential_revision
           ) then 'rate_limited'
           when a.quota_paused then 'quota_paused'
           else 'normal'
         end as admin_status
    from builtin_provider_accounts a
),
filtered as (
  select a.*
    from account_statuses a
   where ($3::text is null or a.provider_kind = $3)
     and ($4::text is null or
          lower(a.name) like $4 escape '\\' or
          lower(coalesce(a.email, '')) like $4 escape '\\')
     and ($5::text is null or a.admin_status = $5)
     and ($6::smallint = 0 or
          ($6 = 1 and exists (
            select 1
              from account_group_accounts membership
             where membership.provider_account_id = a.id
               and membership.account_group_id = $7
          )) or
          ($6 = 2 and not exists (
            select 1
              from account_group_accounts membership
             where membership.provider_account_id = a.id
          )))
)";

// 按 Provider 声明的路径读取两个标量，不把候选账号的额度正文带出数据库
const PLAN_CANDIDATES: &str = "
, fields as (
    select p.key as provider_kind, f.*
    from jsonb_each($10::jsonb) p
    cross join lateral jsonb_to_record(p.value) f(authentication text, plan text[], display text[])
)
select a.id, a.provider_kind, a.authentication_kind, a.plan_type,
       a.provider_quota_json #>> f.plan as observed_type,
       a.provider_quota_json #>> f.display as observed_display
  from filtered join builtin_provider_accounts a using (id)
  left join fields f on f.provider_kind = a.provider_kind
       and f.authentication = a.authentication_kind and a.quota_observed_at is not null";

pub(crate) async fn load_admin_account_page(
    pool: &PgPool,
    budget: &crate::postgres::ObservabilityQueryBudget,
    query: &AdminAccountListQuery,
    plans: Option<&dyn AccountPlanSort>,
    now: DateTime<Utc>,
    active_rate_limited_ids: Vec<String>,
    active_model_revisions: Vec<(String, i64)>,
) -> AdminStoreResult<AdminAccountPageRows> {
    let (model_account_ids, model_revisions): (Vec<_>, Vec<_>) =
        active_model_revisions.into_iter().unzip();

    let provider_kind = query
        .provider_kind
        .as_ref()
        .map(|provider| provider.as_str().to_owned());
    let search_pattern = query
        .search
        .as_deref()
        .map(|search| crate::postgres::literal_contains_pattern(&search.to_lowercase()));
    let status = query.status.map(|status| status.as_str().to_owned());
    let (group_mode, group_id) = match query.group_filter.as_ref() {
        None => (0_i16, None),
        Some(AccountGroupFilter::Group(group_id)) => (1_i16, Some(group_id.as_str().to_owned())),
        Some(AccountGroupFilter::Ungrouped) => (2_i16, None),
    };
    let page_size = i64::from(query.page_size.get());
    let offset = i64::from(query.page - 1).saturating_mul(page_size);
    let order_by = admin_account_order(&query.sort);
    let needs_plan = query
        .sort
        .iter()
        .any(|s| s.field == AdminAccountSortField::PlanType);
    let needs_groups = query
        .sort
        .iter()
        .any(|s| s.field == AdminAccountSortField::Groups);
    let needs_usage = query.sort.iter().any(|s| s.field.uses_retained_usage());
    // 仅按用量或最近使用时间排序时，统计结果已覆盖全部筛选账号
    let candidates = if needs_usage && query.sort.iter().all(|s| s.field.uses_retained_usage()) {
        "sort_values a"
    } else if needs_plan || needs_usage {
        "filtered a join sort_values using (id)"
    } else {
        "filtered a"
    };
    let group_join = if needs_groups {
        "left join group_values using (id)"
    } else {
        ""
    };
    let proxy_join = if query
        .sort
        .iter()
        .any(|s| s.field == AdminAccountSortField::OutboundProxy)
    {
        "left join outbound_proxies proxy on proxy.id = a.outbound_proxy_id"
    } else {
        ""
    };
    let page_sql = format!(
        ", sort_values as (
           select * from unnest($12::text[], $13::bigint[], $14::timestamptz[], $15::text[])
             as facts(id, total_tokens, last_used_at, plan_label)
         ),
         group_values as (
           select a.id, array_agg(lower(g.name) order by lower(g.name)) as group_labels
             from filtered a
             join account_group_accounts m on m.provider_account_id = a.id
             join account_groups g on g.id = m.account_group_id
            group by a.id
         ),
         global_summary as (
           select count(*)::bigint as summary_total,
                  count(*) filter (where admin_status = 'quota_paused')::bigint as summary_quota_paused,
                  count(*) filter (where admin_status = 'normal')::bigint as summary_normal,
                  count(*) filter (where admin_status = 'quota_exhausted')::bigint
                    as summary_quota_exhausted,
                  count(*) filter (where admin_status = 'rate_limited')::bigint
                    as summary_rate_limited,
                  count(*) filter (where admin_status = 'disabled')::bigint
                    as summary_disabled,
                  count(*) filter (where admin_status = 'error')::bigint as summary_error
             from account_statuses
         ),
         filtered_total as (
           select count(*)::bigint as filtered_total from filtered
         ),
         settings as (
           select config_revision, max_concurrent_per_account
             from runtime_settings
            where id = 1
         )
         select coalesce(p.enabled, true) as outbound_proxy_enabled, coalesce(p.max_websocket_connections, 0) as outbound_proxy_max_websocket_connections, p.auto_location, p.detected_location_json, p.location_country, p.location_region, p.location_city, p.location_timezone, a.outbound_proxy_id, a.outbound_proxy_url, a.id, a.provider_kind, a.name, a.notes, a.platform_icon as platform_icon, a.email, a.upstream_user_id,
                p.name as proxy_name, p.last_test_success, p.last_test_ipv4, p.last_test_ipv6,
                p.last_location_detection_json->>'status' as location_status,
                a.upstream_account_id, a.plan_type, a.authentication_kind,
                a.credential_revision, a.has_refresh_token, a.access_token_expires_at,
                a.next_refresh_at, a.enabled, a.quota_settings, a.quota_paused, a.auto_use_quota_credits, a.concurrency_limit, a.rpm_limit, a.weight, a.model_access_json,
                a.credential_state, a.quota_access_state, a.quota_evidence,
                a.quota_access_observed_at, a.quota_reset_at, a.quota_exhaustion_deadline, a.quota_group_limited_until, a.quota_limit_window_minutes, a.last_error_reason,
                a.last_error_message, a.credential_observed_at, a.created_at, a.updated_at,
                filtered_total.filtered_total,
                global_summary.summary_total, global_summary.summary_normal,
                global_summary.summary_quota_paused, global_summary.summary_quota_exhausted, global_summary.summary_rate_limited,
                global_summary.summary_disabled, global_summary.summary_error,
                settings.config_revision, settings.max_concurrent_per_account
           from filtered_total
           cross join global_summary
           cross join settings
           left join lateral (
             select ordered.*, row_number() over ()::bigint as page_position
               from (
                 select a.id
                   from {candidates} {group_join} {proxy_join}
                  order by {order_by}
                  limit $10 offset $11
               ) ordered
           ) page on true
           left join builtin_provider_accounts a on a.id = page.id
           left join outbound_proxies p on p.id = a.outbound_proxy_id
          order by page.page_position"
    );
    // 排序事实与本页总数共享同一快照，避免一次查询混入不同源版本
    let rows = budget
        .run(
            pool,
            "load admin account page",
            |mut connection| async move {
                let mut snapshot =
                    crate::postgres::observability::AnalyticsSnapshot::new_for_accounts(
                        &mut connection,
                    )
                    .await?;
                validate_group_filter(&mut snapshot.tx, query.group_filter.as_ref()).await?;
                let directory = |suffix: &str| {
                    sqlx::query(sqlx::AssertSqlSafe(format!("{DIRECTORY_CTES}{suffix}")))
                        .bind(&active_rate_limited_ids)
                        .bind(now)
                        .bind(&provider_kind)
                        .bind(&search_pattern)
                        .bind(&status)
                        .bind(group_mode)
                        .bind(&group_id)
                        .bind(&model_account_ids)
                        .bind(&model_revisions)
                };
                let mut labels = Vec::new();
                // 套餐和用量共用一组有序 ID，按同一下标回传各列，未请求的列留空
                let sort_ids = if needs_plan {
                    let plans = plans.ok_or_else(|| invalid("missing account plan resolver"))?;
                    let candidates = directory(PLAN_CANDIDATES)
                        .bind(sqlx::types::Json(plans.quota_fields()))
                        .fetch_all(&mut *snapshot.tx)
                        .await
                        .map_err(|error| {
                            postgres_unavailable("read account plan sort candidates", error)
                        })?;
                    let mut ids = Vec::with_capacity(candidates.len());
                    labels.reserve(candidates.len());
                    for row in candidates {
                        ids.push(get::<String>(&row, "id")?);
                        labels.push(plans.label(AccountPlan {
                            provider: get(&row, "provider_kind")?,
                            authentication: get(&row, "authentication_kind")?,
                            plan_type: get(&row, "plan_type")?,
                            observed_type: get(&row, "observed_type")?,
                            observed_display: get(&row, "observed_display")?,
                        }));
                    }
                    ids
                } else if needs_usage {
                    directory(" select id from filtered")
                        .try_map(|row| row.try_get("id"))
                        .fetch_all(&mut *snapshot.tx)
                        .await
                        .map_err(|error| {
                            postgres_unavailable("read account usage sort candidates", error)
                        })?
                } else {
                    Vec::new()
                };
                let (usage_tokens, usage_latest) = if needs_usage {
                    crate::postgres::observability::account_usage_sort_values(
                        &mut snapshot,
                        now,
                        &sort_ids,
                    )
                    .await?
                } else {
                    (Vec::new(), Vec::new())
                };
                let rows = directory(&page_sql)
                    .bind(page_size)
                    .bind(offset)
                    .bind(sort_ids)
                    .bind(usage_tokens)
                    .bind(usage_latest)
                    .bind(labels)
                    .fetch_all(&mut *snapshot.tx)
                    .await
                    .map_err(|source| postgres_unavailable("load admin account page", source))?;
                snapshot.finish().await?;
                Ok(rows)
            },
        )
        .await
        .map_err(|error| admin_store_error(ENTITY, error))?;
    let metadata = rows.first().ok_or_else(|| {
        AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            ENTITY,
            "admin account page metadata is unavailable",
        )
    })?;
    let config_revision = revision_from_row(metadata)?;
    let default_concurrency = unsigned_metadata(metadata, "max_concurrent_per_account")?;
    let total = unsigned_metadata(metadata, "filtered_total")?;
    let summary = AccountSummary {
        total: unsigned_metadata(metadata, "summary_total")?,
        normal: unsigned_metadata(metadata, "summary_normal")?,
        quota_paused: unsigned_metadata(metadata, "summary_quota_paused")?,
        quota_exhausted: unsigned_metadata(metadata, "summary_quota_exhausted")?,
        rate_limited: unsigned_metadata(metadata, "summary_rate_limited")?,
        disabled: unsigned_metadata(metadata, "summary_disabled")?,
        error: unsigned_metadata(metadata, "summary_error")?,
    };
    let accounts = rows
        .into_iter()
        .filter_map(|row| {
            row.try_get::<Option<String>, _>("id")
                .ok()
                .flatten()
                .map(|_| row)
        })
        .map(admin_account_row)
        .collect::<StoreResult<Vec<_>>>()
        .map_err(|error| admin_store_error(ENTITY, error))?;
    Ok(AdminAccountPageRows {
        config_revision,
        default_concurrency,
        accounts,
        total,
        summary,
    })
}

async fn validate_group_filter(
    connection: &mut sqlx::PgConnection,
    filter: Option<&AccountGroupFilter>,
) -> StoreResult<()> {
    let Some(AccountGroupFilter::Group(group_id)) = filter else {
        return Ok(());
    };
    let exists =
        sqlx::query_scalar::<_, bool>("select exists(select 1 from account_groups where id = $1)")
            .bind(group_id.as_str())
            .fetch_one(connection)
            .await
            .map_err(|source| {
                postgres_unavailable("validate admin account group filter", source)
            })?;
    if exists {
        Ok(())
    } else {
        Err(StoreError::NotFound {
            source: None,
            entity: "account group",
            id: group_id.as_str().to_owned(),
        })
    }
}

fn admin_account_order(sort: &[AdminAccountSort]) -> String {
    let Some(last) = sort.last() else {
        return "a.created_at asc, a.id asc".to_owned();
    };
    let mut order = String::new();
    for rule in sort {
        order.push_str(match rule.field {
            AdminAccountSortField::Name => {
                "lower(coalesce(nullif(btrim(a.name), ''), nullif(btrim(a.email), ''), a.upstream_account_id, a.id))"
            }
            AdminAccountSortField::OutboundProxy => "lower(proxy.name)",
            AdminAccountSortField::Status => {
                "case a.admin_status when 'normal' then 0 when 'rate_limited' then 1 when 'quota_exhausted' then 2 when 'quota_paused' then 3 when 'error' then 4 else 5 end"
            }
            AdminAccountSortField::PlanType => "plan_label",
            AdminAccountSortField::Groups => "group_labels",
            AdminAccountSortField::Usage => "total_tokens",
            AdminAccountSortField::LastUsedAt => "last_used_at",
            AdminAccountSortField::ExpiresAt => "a.access_token_expires_at",
        });
        order.push_str(match rule.direction {
            AdminSortDirection::Asc => " asc nulls first, ",
            AdminSortDirection::Desc => " desc nulls last, ",
        });
    }
    // 仅在全部规则相同时沿用末列的稳定顺序，避免提前按 ID 排序遮蔽后续规则
    if matches!(
        last.field,
        AdminAccountSortField::PlanType | AdminAccountSortField::Groups
    ) {
        order.push_str(match last.direction {
            AdminSortDirection::Asc => "a.created_at asc, ",
            AdminSortDirection::Desc => "a.created_at desc, ",
        });
    }
    order.push_str(match last.direction {
        AdminSortDirection::Asc => "a.id asc",
        AdminSortDirection::Desc => "a.id desc",
    });
    order
}

pub(super) fn revision_from_row(row: &sqlx::postgres::PgRow) -> AdminStoreResult<AdminRevision> {
    let value = row.try_get::<i64, _>("config_revision").map_err(|_| {
        AdminStoreError::new(
            AdminStoreErrorKind::Invalid,
            ENTITY,
            "persisted config revision is invalid",
        )
    })?;
    let revision = Revision::new(u64::try_from(value).map_err(|_| {
        AdminStoreError::new(
            AdminStoreErrorKind::Invalid,
            ENTITY,
            "persisted config revision is invalid",
        )
    })?)
    .map_err(|error| admin_store_error(ENTITY, error))?;
    admin_revision(revision)
}

fn unsigned_metadata(row: &sqlx::postgres::PgRow, column: &'static str) -> AdminStoreResult<u64> {
    row.try_get::<i64, _>(column)
        .ok()
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| {
            AdminStoreError::new(
                AdminStoreErrorKind::Invalid,
                ENTITY,
                format!("persisted {column} is invalid"),
            )
        })
}
