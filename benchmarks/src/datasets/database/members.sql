-- 所有平台的账号都加入同一组，以便验证原生分组的可见范围
insert into account_group_accounts(account_group_id, provider_account_id, created_at)
select 'grp_00000000000000000000000000000001', id, now() from provider_accounts;
