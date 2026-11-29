-- 账号独立选择展示图标，未设置时使用 Provider 默认图标
alter table provider_accounts add column platform_icon text;
