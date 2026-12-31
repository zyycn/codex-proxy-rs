//! 排班编辑器的分页目录、草稿投影与跨页覆盖统计

use super::database_error;
use gateway_admin::model::account_schedules::{
    ScheduleAccount, ScheduleGroup, ScheduleItem, ScheduleList, ScheduleQuery, ScheduleScope,
    ScheduleSummary,
};
use gateway_admin::ports::store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult};
use gateway_core::account::duty::{DailyShift, SchedulePolicy};
use sqlx::{PgPool, Postgres, Row, postgres::PgArguments, query::Query, types::Json};

// 同一个匹配集合用于总数、当页与全局统计，草稿覆盖只在当前只读事务内生效
const DIRECTORY: &str = r#"
with draft as (
    select kind,id,action->'set' as shifts from jsonb_to_recordset($1) as d(kind text,id text,action jsonb)
), enrolled as (
    select coalesce(account_id,group_id) id, case when account_id is null then 'group' else 'account' end kind, shifts
    from account_schedules
), effective as (
    select e.* from enrolled e where not $2 and not exists(select 1 from draft d where (d.kind,d.id)=(e.kind,e.id))
    union all select id,kind,shifts from draft where shifts is not null
), directory as (
    select 'account' kind,a.id,coalesce(nullif(a.name,''),nullif(a.email,''),a.id) name
    from builtin_provider_accounts a where $3 <> 'group'
    union all select 'group',id,name from account_groups where $3 <> 'account'
), matches as (
    select d.* from directory d
    where ($3 <> 'roster' or exists(select 1 from effective e where (e.kind,e.id)=(d.kind,d.id)))
    and ($4='' or (d.kind='group' and d.id=$4) or (d.kind='account' and exists(
        select 1 from account_group_accounts m where m.provider_account_id=d.id and m.account_group_id=$4)))
    and ($5='' or strpos(lower(d.name),lower($5))>0 or strpos(lower(d.kind||':'||d.id),lower($5))>0
        or (d.kind='account' and exists(select 1 from account_group_accounts m join account_groups g on g.id=m.account_group_id
            where m.provider_account_id=d.id and strpos(lower(g.name),lower($5))>0)))
)
"#;

const PAGE: &str = r#"
select p.*,a.provider_kind,a.authentication_kind,a.plan_type,a.quota_observed_at is not null as cached,
    array(select account_group_id from account_group_accounts m where m.provider_account_id=a.id order by account_group_id) as group_ids,
    e.shifts
from (select * from matches order by kind,name,id limit $6 offset $7) p
left join builtin_provider_accounts a on p.kind='account' and a.id=p.id
left join enrolled e on (e.kind,e.id)=(p.kind,p.id)
order by p.kind,p.name,p.id
"#;

// 每个账号的个人与分组班次先取并集，然后仅在区间端点累计人数
const SUMMARY: &str = r#"
, calendars as (
    select e.kind,e.id,coalesce(range_agg(span) filter(where span is not null),'{}'::int4multirange) hours
    from effective e left join lateral (
        select int4range(s.start,case when s.start<s."end" then s."end" else 1440 end,'[)') span
        from jsonb_to_recordset(e.shifts) s(start int,"end" int)
        union all select int4range(0,s."end",'[)') from jsonb_to_recordset(e.shifts) s(start int,"end" int)
        where s.start>=s."end"
    ) spans on true group by e.kind,e.id
), sources as (
    select id as account_id,* from calendars where kind='account'
    union all select m.provider_account_id,c.* from calendars c join account_group_accounts m on m.account_group_id=c.id
    join builtin_provider_accounts a on a.id=m.provider_account_id where c.kind='group'
), accounts as (
    select s.account_id,range_agg(s.hours) hours,bool_or(m.id is not null) visible,
        coalesce(array_agg(p.key order by p.key) filter(where p.key is not null),'{}') targets,
        coalesce(range_agg(s.hours) filter(where p.key is null),'{}'::int4multirange) fixed
    from sources s left join matches m on (s.kind,s.id)=(m.kind,m.id)
    left join unnest($7::text[]) p(key) on p.key=s.kind||':'||s.id
    group by s.account_id
), named as (
    select m.*,coalesce(nullif(a.name,''),nullif(a.email,''),a.id) name
    from accounts m join builtin_provider_accounts a on a.id=m.account_id
), cohorts as (
    select targets,fixed,count(*) n,min(name) example from named
    where cardinality(targets)>0 group by targets,fixed
), spans as (
    select unnest(hours) span,fixed_only from accounts cross join (values(false),(true)) v(fixed_only)
    where visible and (not fixed_only or cardinality(targets)=0)
), edges as (
    select at,0 delta,fixed_only from (values(0),(1440)) a(at) cross join (values(false),(true)) v(fixed_only)
    union all select lower(span),1,fixed_only from spans union all select upper(span),-1,fixed_only from spans
), boundaries as (
    select fixed_only,at,sum(delta) delta from edges group by fixed_only,at having sum(delta)<>0 or at in (0,1440)
), bands as (
    select fixed_only,at as start,lead(at) over w as "end",sum(delta) over w as count from boundaries
    window w as (partition by fixed_only order by at)
), series as (
    select fixed_only,jsonb_agg(jsonb_build_object('start',start,'end',"end",'count',count) order by start) bands
    from bands where "end" is not null group by fixed_only
), totals as (select count(*) pool from builtin_provider_accounts)
select jsonb_build_object(
    'targetCount',(select count(*) from effective),'poolCount',pool,
    'available',pool-(select count(*) from accounts where not hours @> $6::int),
    'offDuty',(select min(name) from named where not hours @> $6::int),
    'visible',(select count(*) from accounts where visible),
    'current',(select count(*) from accounts where visible and hours @> $6::int),
    'bands',(select bands from series where not fixed_only),
    'editing',jsonb_build_object(
        'available',pool-(select count(*) from accounts where cardinality(targets)>0 or not hours @> $6::int),
        'offDuty',(select min(name) from named where cardinality(targets)=0 and not hours @> $6::int),
        'bands',(select bands from series where fixed_only),
        'cohorts',coalesce((select jsonb_agg(jsonb_build_object(
            'targets',targets,'count',n,'example',example,
            'fixed',array(select array[lower(r),upper(r)] from unnest(fixed) r)
        )) from cohorts),'[]'::jsonb)
    )
) as summary from totals
"#;

fn bind_query<'a>(suffix: &'static str, q: &'a ScheduleQuery) -> Query<'a, Postgres, PgArguments> {
    let scope = match q.scope {
        ScheduleScope::Roster => "roster",
        ScheduleScope::Account => "account",
        ScheduleScope::Group => "group",
    };
    sqlx::query(sqlx::AssertSqlSafe(format!("{DIRECTORY}{suffix}")))
        .bind(Json(&q.targets))
        .bind(q.clear)
        .bind(scope)
        .bind(&q.group_id)
        .bind(q.search.trim())
}

pub(super) async fn page(pool: &PgPool, q: &ScheduleQuery) -> AdminStoreResult<ScheduleList> {
    let mut tx = pool.begin().await.map_err(database_error)?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await
        .map_err(database_error)?;
    let (revision, Json(policy)) = sqlx::query_as::<_, (i64, Json<SchedulePolicy>)>(
        "select config_revision,account_schedule_policy from runtime_settings where id=1",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(database_error)?;
    if q.revision.is_some_and(|version| version != revision as u64) {
        return Err(AdminStoreError::new(
            AdminStoreErrorKind::StaleRevision,
            super::ENTITY,
            "配置版本已更新，请重新打开排班表",
        ));
    }
    let counts = bind_query(
        "select (select count(*) from matches) as total, exists (
             select 1 from draft d where d.shifts is not null and (
                 (d.kind='account' and not exists(select 1 from builtin_provider_accounts a where a.id=d.id))
                 or (d.kind='group' and not exists(select 1 from account_groups g where g.id=d.id))
             )
         ) as missing_target",
        q,
    )
        .fetch_one(&mut *tx)
        .await
        .map_err(database_error)?;
    if counts.get("missing_target") {
        return Err(AdminStoreError::new(
            AdminStoreErrorKind::StaleRevision,
            super::ENTITY,
            "排班对象已删除",
        ));
    }
    let total = counts.get("total");
    let rows = bind_query(PAGE, q)
        .bind(i64::from(q.page_size))
        .bind(i64::from(q.page - 1) * i64::from(q.page_size))
        .fetch_all(&mut *tx)
        .await
        .map_err(database_error)?;
    let items: Vec<_> = rows
        .into_iter()
        .map(|row| {
            let shifts = row
                .get::<Option<Json<Vec<DailyShift>>>, _>("shifts")
                .map(|v| v.0);
            let id = row.get("id");
            let name = row.get("name");
            if row.get::<&str, _>("kind") == "group" {
                ScheduleItem::Group {
                    group: ScheduleGroup { id, name },
                    shifts,
                }
            } else {
                ScheduleItem::Account {
                    account: ScheduleAccount {
                        id,
                        name,
                        group_ids: row.get("group_ids"),
                        provider_kind: row.get("provider_kind"),
                        authentication_kind: row.get("authentication_kind"),
                        plan_type: row.get("plan_type"),
                        has_cached_quota: row.get("cached"),
                        plan_type_display: None,
                    },
                    shifts,
                }
            }
        })
        .collect();
    let groups = if q.revision.is_none() {
        Some(
            sqlx::query_as::<_, (String, String)>(
                "select id,name from account_groups order by name,id",
            )
            .fetch_all(&mut *tx)
            .await
            .map_err(database_error)?
            .into_iter()
            .map(|(id, name)| ScheduleGroup { id, name })
            .collect(),
        )
    } else {
        None
    };
    let summary = if let Some(minute) = q.summary_minute {
        // 只有当前排班页能被就地拖动，其他来源只提供固定覆盖与人数
        let editable: Vec<_> = items
            .iter()
            .filter(|_| q.scope == ScheduleScope::Roster)
            .map(|item| match item {
                ScheduleItem::Account { account, .. } => format!("account:{}", account.id),
                ScheduleItem::Group { group, .. } => format!("group:{}", group.id),
            })
            .collect();
        let row = bind_query(SUMMARY, q)
            .bind(i32::from(minute))
            .bind(editable)
            .fetch_one(&mut *tx)
            .await
            .map_err(database_error)?;
        Some(
            row.try_get::<Json<ScheduleSummary>, _>("summary")
                .map_err(database_error)?
                .0,
        )
    } else {
        None
    };
    tx.commit().await.map_err(database_error)?;
    Ok(ScheduleList {
        revision: revision as u64,
        policy,
        total,
        items,
        groups,
        summary,
    })
}
