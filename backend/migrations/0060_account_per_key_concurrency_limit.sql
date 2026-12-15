-- 单账号单 Key 并发上限，NULL 表示不单独限制
alter table provider_accounts
  add column per_key_concurrency_limit bigint,
  add constraint provider_accounts_per_key_concurrency_limit_ck check (
    per_key_concurrency_limit is null or per_key_concurrency_limit between 1 and 4294967295
  );
