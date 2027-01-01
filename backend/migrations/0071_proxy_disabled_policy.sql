alter table outbound_proxies
    add column disabled_policy text not null default 'deployment_default'
    check (disabled_policy in ('deployment_default', 'pause_accounts'));

create view account_outbound_proxies as
select p.*, (not p.enabled and p.disabled_policy = 'pause_accounts') as requests_blocked
from outbound_proxies p;

-- 权限快照须覆盖所有绑定，包括退出路由后仍被连接持有的账号。
-- 独立插件账号沿用原有约束，禁用代理时禁止回退。
create view egress_blocked_provider_accounts as
select a.id from provider_accounts a
join account_outbound_proxies p on p.id = a.outbound_proxy_id
where p.requests_blocked or (a.plugin_instance_id is not null and not p.enabled);
