# v3.61.0

## 新增功能

- xAI 支持接入 Responses API Key 上游，Antigravity 支持接入 GenAI API Key 上游，两者均可与 OAuth 账号并存
- 管理端侧栏显示当前运行版本的发布通道

## 优化改进

- 智能调度综合当前并发与同模型最近 60 秒的请求量评分，已有的 `loadWeight` 同时控制两项负载的权重
- 系统更新显示所选通道的已发布版本和对应说明，仅在存在可安装的更高版本时提示升级

## 问题修复

- 修复 OpenAI 延迟返回的额度观测可能覆盖较新额度快照的问题
- 修复账号列表的 Token 用量与所展示的额度窗口不一致的问题，区分零用量和缺少统计
- 修复下拉选项字重不稳定和账号详情显示空 Token 数值的问题
- HTTP 响应和 Responses 错误事件保留上游各类错误中的 `Retry-After` 与 `retry-after-ms`

## 升级须知

- 直接调用管理端版本与更新 API 时，需兼容 `latestVersion` 为 `null`，并使用 `hasUpdate` 判断是否存在可安装的更新
