-- 备份完成后保留执行代次，删除单独领取
alter table backup_records
  add column lease_owner text,
  add column execution_generation bigint not null default 0 check (execution_generation >= 0),
  add column lease_until timestamptz,
  add column retired_keys text[] not null default '{}',
  add constraint backup_records_lease_ck check (
    (lease_owner is null) = (lease_until is null)
    and (lease_owner is null or (execution_generation > 0 and status in ('dumping','uploading','deleting')))
  );

-- items 只含条目序号、平台、状态、已导入账号 ID 和安全提示，输入仅留在接收进程
create table account_import_tasks (
  task_id uuid primary key,
  actor jsonb not null,
  submission_id uuid not null,
  fingerprint bytea not null check (octet_length(fingerprint) = 32),
  lease_owner text not null,
  execution_generation bigint not null check (execution_generation > 0),
  lease_until timestamptz not null,
  created_at timestamptz not null,
  finished_at timestamptz,
  stop_requested boolean not null,
  items jsonb not null check (jsonb_typeof(items) = 'array' and jsonb_array_length(items) between 1 and 200),
  unique (actor, submission_id)
);

-- 计费先于发送登记，不依赖请求观测或 Key 凭据的存续
create table client_api_key_pending_charges (
  request_id text primary key,
  client_api_key_id text not null,
  instance_id text not null,
  config_revision bigint not null,
  registered_at timestamptz not null default clock_timestamp(),
  lease_until timestamptz not null,
  -- 按尝试序号保存观测时间与已知费用，金额缺失不能推定免费
  attempts jsonb not null default '{}' check (jsonb_typeof(attempts) = 'object'),
  needs_review boolean not null default false,
  completed_at timestamptz,
  amount_usd numeric(20,10) check (amount_usd >= 0),
  check ((completed_at is null) = (amount_usd is null)),
  check (not needs_review or completed_at is null)
);
create index client_api_key_pending_charges_expiring
  on client_api_key_pending_charges (lease_until)
  where completed_at is null and not needs_review;
create index client_api_key_pending_charges_completed
  on client_api_key_pending_charges (client_api_key_id, completed_at)
  where completed_at is not null;
create index client_api_key_pending_charges_review
  on client_api_key_pending_charges (client_api_key_id)
  where needs_review;

-- 部署身份随单例设置持久化，首次绑定后不能再按单机启动
alter table runtime_settings
  add column cluster_id text,
  add column cluster_timezone text,
  add column coordination_generation uuid,
  add column coordination_initialized boolean not null default false,
  add constraint runtime_settings_cluster_binding_ck check (
    (cluster_id is null and cluster_timezone is null and coordination_generation is null and not coordination_initialized)
    or (cluster_id is not null and cluster_timezone is not null and coordination_generation is not null)
  );
