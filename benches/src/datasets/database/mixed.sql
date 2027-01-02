-- 只有混合数据集需要插件实例与绑定，插件包仅作为外键目标
insert into plugin_update_sources(plugin_id, source_json) values ('bench.test', '{}');
insert into plugin_artifacts(sha256, plugin_id, metadata_json, source_json, archive, accepted_at)
values (repeat('a', 64), 'bench.test', '{"version":"1.0.0"}', '{}', decode('00','hex'), now());
insert into plugin_instances(id, artifact_sha256, name, enabled, configuration_json, bindings_json, revision)
values ('11111111-1111-4111-8111-111111111111', repeat('a', 64), 'Bench', true, '{}', '[]', 1);
insert into plugin_providers(provider_kind, plugin_id, instance_id)
select 'p-bench', 'bench.test', id from plugin_instances;

insert into provider_accounts(
    id, provider_kind, name, upstream_user_id, authentication_kind,
    provider_credentials_json, credential_revision, has_refresh_token,
    enabled, credential_state, credential_observed_at, created_at, updated_at,
    plugin_instance_id, plugin_resource_key, plugin_account_revision, rpm_limit
)
select 'plugin_' || i, p.provider_kind, 'Plugin ' || i, 'plugin-user-' || i, 'oauth',
       '{}', 1, false, true, 'ready', now(), now(), now(),
       p.instance_id, 'account-' || i, 1, 60
from generate_series(0, 99) i cross join plugin_providers p;
