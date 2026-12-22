-- 默认允许未识别的客户端，已设置的最低版本继续独立生效
ALTER TABLE runtime_settings
    ADD COLUMN require_codex_client BOOLEAN NOT NULL DEFAULT FALSE;
