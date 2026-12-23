# v3.69.0-rc.1

## 新增功能

- Antigravity OAuth 接入 AICode，按账号实际权益提供模型和分组额度
- Antigravity 生成响应返回 Google One AI 积分余额时，自动更新账号余额
- 用量记录的 Token 详情新增缓存写入量

## 优化改进

- Antigravity 合并同一账号的并发额度查询，单个账号刷新失败时独立延后重试
- 更新 Gemini 4 Argon 和 Carbon 的内置参考价，补充 `gemini-3.8-flash-tiered` 计价
- 表格改为开启「调整列宽」后拖动标尺，避免误拖表头

## 问题修复

- 修复 OpenAI 和 xAI 仅命中缓存偏好时，原账号失效后无法重选账号的问题
- 修复跨额度窗口的请求用量归属错误，本地请求按完成时间计入对应窗口
- 修复 Antigravity 用量记录遗漏默认思考档位的问题，重试时按实际选中的模型记录

## 升级须知

- 旧版 Antigravity OAuth 账号需在账号页重新授权，粘贴官方页面显示的授权码，或重新导入已通过新授权流程取得的凭据
- Antigravity OAuth 不再支持 `countTokens`，需要预先计数时请使用支持该方法的 GenAI API Key 账号
