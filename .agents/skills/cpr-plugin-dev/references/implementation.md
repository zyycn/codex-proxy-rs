# 清单与处理器实现

先按[插件入口](../SKILL.md#先读职责边界)划定职责，对照能力、清单与 SDK 类型

## 清单与处理器

- **声明**　依[扩展项简写](../../../../backend/crates/gateway-plugin/sdk/docs/manifest.md#扩展项简写)声明能力与阶段。插件身份、扩展项 ID 须与规范化清单及运行注册一致
- **规范化**　作者清单交 `Manifest::from_author_slice`。勿手写 `package`、固定阶段或重复注册。CLI 生成平台、协议与资源摘要。禁用全版本通配
- **配置**　宿主依 `configurationSchema` 生成默认配置，完整即可启用。声明真实必填项与 `secretFields`，免设安装向导。默认绑定的空范围不限请求
- **会话**　Rust 仅依赖公开 `gateway-plugin-sdk`。异步辅助启用 `io`，由 `PluginSession` 管理握手、回调关联、流控、取消与关闭
- **注册**　优先用 `PluginBuilder::from_json` 组合 `.middleware`、`.management`、`.command_line` 和 `.on(methods::..., handler)`，由构建器注册并检查。单中间件可用 `MiddlewarePlugin`
- **诊断**　stdout 专供二进制协议，禁用 `println!`。日志走 `host.log`，严禁输出 secret 或完整请求

## 中间件与宿主服务

| 范围 | 约束 |
| --- | --- |
| 中间件 | `request` 覆盖逻辑请求，`attempt` 在每次选号后执行，重试时防止重复副作用。`next` 仅消费一次。HTTP、WebSocket、服务、模型各用类型化视图。复用 SDK 正文保留、流式映射、SSE、取消与流控 |
| 数据 | [账号与凭据](../../../../backend/crates/gateway-plugin/sdk/docs/capabilities.md#账号与凭据)走 `host.auth.*`，[状态、日志与迁移](../../../../backend/crates/gateway-plugin/sdk/docs/capabilities.md#状态日志与迁移)中的持久化走已声明命名空间的 `host.state.*`。禁止直连宿主数据库 |
| 回调 | [完整信任](../../../../backend/crates/gateway-plugin/sdk/docs/manifest.md#完整信任)下不增设权限或访问域声明。资源由插件选择，宿主校验父调用、期限、取消、实例 revision 与事务 |
| 模型、网络、亲和 | 使用当前父调用的受管回调。管理、CLI 等独立入口显式传 [Key ID](../../../../backend/crates/gateway-plugin/sdk/docs/capabilities.md#key模型与模型调用)，请求阶段继承父身份 |
| 主动调用 | HTTP 用 `dispatch_http`，类型化服务用 `HostClient::service`。禁止从 SDK 操作名推导管理路由。执行与账单事实归宿主 |
| 路由、调度 | 仅读宿主投影，遵循会话与亲和合同。身份头可能隐藏，不依赖原始认证头或用缓存键虚构身份 |
| 上游适配 | 自定义编码、路径或响应解析用[受管上游适配器](../../../../backend/crates/gateway-plugin/sdk/docs/upstream-adapters.md)。选号后终端处理，不调用 `next` 或自行换号重试。普通报文加工用中间件 |
