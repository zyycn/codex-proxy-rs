-- 发行构建和在线预检共用。表按列名比较，视图按对外投影顺序比较，忽略物理列号和 OID
with relations as materialized (
    select c.oid, c.relname, c.relkind
    from pg_catalog.pg_class c
    where c.relnamespace = current_schema()::regnamespace
      and c.relkind in ('r', 'p', 'v', 'm', 'S', 'i', 'I', 'f')
      and ($1::text[] is null or c.relname::text = any($1))
      and c.relname <> '_sqlx_migrations'
), objects(name, shape) as (
    select r.relname::text, jsonb_build_array(r.relkind, (
        select jsonb_agg(jsonb_build_array(
            a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull,
            a.attidentity, a.attgenerated, pg_get_expr(d.adbin, d.adrelid)
        ) order by case when r.relkind in ('v', 'm') then a.attnum end, a.attname collate "C")
        from pg_catalog.pg_attribute a
        left join pg_catalog.pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum
        where a.attrelid = r.oid and a.attnum > 0 and not a.attisdropped
    ))
    from relations r where r.relkind not in ('i','I')
    union all
    select r.relname, jsonb_build_array(
        r.relkind, t.relname, i.indisvalid, i.indisready, i.indisunique, i.indisprimary,
        i.indnullsnotdistinct, i.indnkeyatts, pg_get_expr(i.indpred, i.indrelid),
        array(select pg_get_indexdef(i.indexrelid, n, false) from generate_series(1, i.indnatts) n)
    )
    from relations r join pg_catalog.pg_index i on r.oid = i.indexrelid
    join pg_catalog.pg_class t on t.oid = i.indrelid
    where t.relname <> '_sqlx_migrations'
    union all
    select r.relname || ':constraint:' || c.conname, jsonb_build_array(
        c.contype, c.convalidated, pg_get_constraintdef(c.oid)
    )
    from relations r join pg_catalog.pg_constraint c on c.conrelid = r.oid
    where c.contype <> 'n'
    union all
    select r.relname || ':trigger:' || t.tgname, jsonb_build_array(
        t.tgtype, t.tgenabled, pg_get_triggerdef(t.oid, true)
    )
    from relations r join pg_catalog.pg_trigger t on t.tgrelid = r.oid
    where not t.tgisinternal
)
select coalesce(jsonb_object_agg(name, encode(sha256(convert_to(shape::text, 'UTF8')), 'hex')), '{}'::jsonb)
from objects
