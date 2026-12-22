-- 原账号失效时默认允许旧会话迁移
ALTER TABLE runtime_settings
    ADD COLUMN migrate_session_on_account_loss BOOLEAN NOT NULL DEFAULT TRUE;
