-- 保留编号 0 作为有效绑定，验证每批清理只删除过期记录
insert into plugin_endpoint_accounts(instance_id, client_api_key_id, task_digest, provider_account_id, expires_at)
select instance_id, 'bench-key-0', sha256(int8send(i)), 'plugin_0',
       case when i = 0 then now() + interval '1 day' else now() - interval '1 day' end
from plugin_providers cross join generate_series($1::bigint, $2::bigint) i;
