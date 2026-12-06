# v3.62.1-rc.3

## 优化改进

- 加快按路由组或 Client Key 筛选用量、加载共享分组的 Key 列表，以及按用量或最近使用时间排序已筛选的账号
- 批量导出账号凭据时一次核对所选账号的导出能力，按账号保留审计记录
- 缩短批量写入用量记录和迁移插件状态时的数据库事务

## 问题修复

- 模型发现和路由按当前 Key 可用账号的实际能力选择模型，GenAI 模型列表也会显示仅支持 `countTokens` 的模型
- 修正从 models.dev 导入模型价格时对音频输入价格和长上下文计价阈值的匹配
- 插件打包时即可发现资源路径的大小写重名和文件与目录冲突

## 升级须知

- 从 RC.2 升级后，Antigravity OAuth 账号恢复默认定时刷新。原先选择「零主动探测」的用户需在系统设置中重新选择
- 通过管理 API 或插件修改该策略时，请将 `antigravityBackgroundRefresh` 改为 `providerSettings.antigravity.backgroundRefresh`
