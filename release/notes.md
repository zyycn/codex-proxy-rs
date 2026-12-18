# v3.66.1-rc.1

## 问题修复

- 修复 OpenAI 明确返回刷新令牌已过期、已使用或已撤销时，后台仍反复尝试续期的问题
- 修复指定客户端身份后，Responses 请求中的 `client_metadata.originator` 仍沿用原值的问题
- 在账号亲和的优先和严格模式下，Responses 和 Chat Completions 缺少 Codex 会话标识时，会依次参考 `X-Session-ID` 和 `X-Conversation-ID` 选择账号

## 升级须知

- 通过管理 API 手动刷新或仅用刷新令牌导入 OpenAI 账号时，若上游以 `401` 明确告知刷新令牌失效，错误码从 `50201` 改为 `40001`，请重新授权该账号
