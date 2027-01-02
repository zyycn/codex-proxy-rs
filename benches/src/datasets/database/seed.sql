-- 两组数据共用相同的 Key、账号组与内置账号
insert into client_api_keys(id, name, key, created_at, updated_at)
select 'bench-key-' || i, 'Key ' || i, 'bench-only-' || i, now(), now()
from generate_series(0, 3) i;

insert into account_groups(id, name, color, created_at, updated_at)
values ('grp_00000000000000000000000000000001', 'Bench', '#2563EBFF', now(), now());

insert into provider_accounts(
    id, provider_kind, name, upstream_user_id, authentication_kind,
    provider_credentials_json, credential_revision, has_refresh_token,
    enabled, credential_state, credential_observed_at, created_at, updated_at
)
select 'acct_' || i, 'openai', 'Account ' || i, 'user-' || i, 'oauth',
       '{}', 1, false, true, 'ready', now(), now(), now()
from generate_series(0, 9) i;
