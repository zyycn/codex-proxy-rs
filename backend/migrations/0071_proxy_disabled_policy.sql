alter table outbound_proxies
    add column disabled_policy text not null default 'deployment_default'
        check (disabled_policy in ('deployment_default', 'pause_requests'));
