ALTER TABLE runtime_settings
    -- 原账号失效时默认允许旧会话迁移
    ADD COLUMN migrate_session_on_account_loss BOOLEAN NOT NULL DEFAULT TRUE,
    -- 默认允许未识别的客户端，已设置的最低版本继续独立生效
    ADD COLUMN require_codex_client BOOLEAN NOT NULL DEFAULT FALSE,
    -- 会话策略单独推进版本，账号保护和其他设置变动不影响会话计数
    ADD COLUMN session_error_protection_json JSONB NOT NULL DEFAULT
        '{"enabled":false,"rules":[],"threshold":3,"windowSeconds":600,"durationSeconds":3600,"message":"This session is frozen. Try again in {remaining_seconds} seconds"}'::jsonb,
    ADD COLUMN session_error_protection_revision BIGINT NOT NULL DEFAULT 1 CHECK (session_error_protection_revision > 0);
