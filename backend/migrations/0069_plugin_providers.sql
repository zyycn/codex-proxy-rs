-- 删除实例保留平台标识，防止新安装的实例接管历史名称和引用
create table plugin_providers (
    provider_kind text primary key check (
        provider_kind collate "C" ~ '^p-[a-z0-9]([a-z0-9-]*[a-z0-9])?$'
        and length(provider_kind) <= 64
    ),
    plugin_id text not null,
    instance_id uuid unique references plugin_instances(id) on delete set null,
    catalog_revision bigint not null default 0 check (catalog_revision >= 0),
    models_json jsonb not null default '[]' check (jsonb_typeof(models_json) = 'array'),
    unique (instance_id, provider_kind)
);

-- 共用账号 ID、分组、计量和代理约束，私有凭据沿用账号 JSONB 文档
alter table provider_accounts
    add column plugin_instance_id uuid,
    add column plugin_resource_key text,
    add column plugin_account_revision bigint,
    add column plugin_unavailable_until timestamptz,
    drop constraint provider_accounts_authentication_kind_ck,
    add constraint provider_accounts_authentication_kind_ck check (
        (plugin_instance_id is null and authentication_kind ~ '^[a-z][a-z0-9_]{0,63}$')
        or (plugin_instance_id is not null
            and octet_length(authentication_kind) between 1 and 128
            and authentication_kind ~ '[^[:space:]]'
            and authentication_kind !~ '[[:cntrl:]]')
    ),
    add constraint provider_accounts_plugin_owner_fk
        foreign key (plugin_instance_id, provider_kind) references plugin_providers(instance_id, provider_kind),
    add constraint provider_accounts_plugin_owner_ck check (
        (plugin_instance_id is null and provider_kind not like 'p-%'
            and plugin_resource_key is null and plugin_account_revision is null
            and plugin_unavailable_until is null)
        or (plugin_instance_id is not null and plugin_resource_key is not null
            and plugin_resource_key collate "C" ~ '^[a-z0-9][a-z0-9_.-]{0,63}$'
            and plugin_account_revision is not null and plugin_account_revision > 0
            and rpm_limit is not null)
    );

create unique index provider_accounts_plugin_resource_idx
    on provider_accounts (plugin_instance_id, plugin_resource_key)
    where plugin_instance_id is not null;

-- 管理、凭据和后台任务只操作内置账号，读写都在数据库内按同一条件过滤
create view builtin_provider_accounts as
    select * from provider_accounts where plugin_instance_id is null
    with local check option;

create view active_plugin_providers as
    select p.provider_kind, p.instance_id, p.catalog_revision, p.models_json,
           i.revision, i.artifact_sha256
    from plugin_providers p
    join plugin_instances i on i.id = p.instance_id
    join plugin_artifacts a on a.sha256 = i.artifact_sha256
    where i.enabled and a.accepted_at is not null and a.plugin_id=p.plugin_id;

-- 账号事实与分组成员必须投影同一范围，防止快照出现悬空成员
create view routing_provider_accounts as
    select id, provider_kind, authentication_kind, model_access_json
    from provider_accounts a
    where plugin_instance_id is null
       or (enabled and exists (select 1 from active_plugin_providers p where p.instance_id = a.plugin_instance_id));
