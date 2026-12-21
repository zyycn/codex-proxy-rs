-- 支持限制仅允许已识别的 Codex 客户端访问模型数据面，默认关闭
ALTER TABLE runtime_settings
    ADD COLUMN require_codex_client BOOLEAN NOT NULL DEFAULT FALSE;
