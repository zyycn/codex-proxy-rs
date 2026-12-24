# v3.69.0

## 新增功能

- Antigravity OAuth 新增 AICode 支持，按账号的项目和权益自动选路
- OpenAI OAuth 账号可查看登录设备，支持单独登出其他设备或登出全部设备
- 主动重置卡新增「混合触发」，剩余周额度降至设定值或卡片临期时均可自动用卡
- 有 Sound 权限的 OpenAI 付费 OAuth 账号可生成和续写音频、查询公共音色，Codex CLI 需单独[配置 MCP 服务](https://github.com/zyycn/codex-proxy-rs/blob/v3.69.0/deploy/README.md#sound-和视频工具)
- 管理后台和 API Key 用量查询页支持日语
- 用量记录的 Token 详情新增缓存写入量

## 优化改进

- 降低 OpenAI 大上下文和流式请求的 CPU 与内存开销
- 可选的 OpenAI 账号额度全部耗尽时，Codex 会显示已知的最早恢复时间
- Antigravity 合并同一账号的并发额度查询，单个账号刷新失败时独立延后重试
- Antigravity 生成响应返回 Google One AI 积分余额时，自动更新账号余额
- 更新 Gemini 4 Argon 和 Carbon 的内置参考价，补充 `gemini-3.8-flash-tiered` 计价
- 各主要列表分别记住每页显示条数
- 表格改为开启「调整列宽」后拖动标尺，避免误拖表头
- 账号较多时，滚动列表和展开统计详情更流畅
- 缩短明暗主题切换的等待时间

## 问题修复

- 修复 OpenAI 和 xAI 仅命中缓存偏好时，原账号失效后无法重选账号的问题
- 跨额度窗口的本地请求改按完成时间计入对应窗口
- 修复部分 Antigravity 账号模型不全、套餐未知或额度显示不准确的问题
- Antigravity OAuth 请求在首次输出前收到 401 时，可用新凭据在原账号安全重试一次
- 修复 Antigravity 用量记录遗漏默认思考档位的问题
- 修复表格刷新后「最后使用」时间不准确的问题
- 修复切换明暗主题时表格短暂显示旧底色的问题

## 升级须知

- 使用旧版授权流程的 Antigravity OAuth 账号需在账号页重新授权并粘贴官方页面显示的授权码，或重新导入新流程取得的凭据
- 仅有 AICode 目录的账号不支持 `countTokens`，需要预先计数时请使用有 Cloud Code 项目的账号或支持计数的 GenAI API Key 账号
- 通过管理 API 更新运行设置时，须同时提交 `resetCreditOnLowWeeklyQuota` 和 `resetCreditAlsoOnExpiry`，沿用原用卡策略时将后者设为 `false`
- 通过插件 SDK 写入运行设置时，需保留新增的 `reset_credit_also_on_expiry` 字段
