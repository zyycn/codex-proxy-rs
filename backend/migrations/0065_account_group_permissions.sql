-- 功能权限按 Key 合并，模型范围与服务档位各自独立
alter table account_groups
  add column permissions_json jsonb not null default '{}'::jsonb,
  add constraint account_groups_permissions_ck check (
    jsonb_typeof(permissions_json) = 'object'
    and not jsonb_path_exists(permissions_json, 'strict $.* ? (@.type() != "boolean")')
  );

update account_groups
set permissions_json = jsonb_build_object(
  'image_generation', allow_image_generation,
  'subagents', allow_subagents
);

alter table account_groups
  drop column allow_image_generation,
  drop column allow_subagents;
