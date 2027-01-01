alter table outbound_proxies
    add column block_fallback_when_disabled boolean not null default false;
