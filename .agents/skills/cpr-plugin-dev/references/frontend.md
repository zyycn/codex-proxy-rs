# 插件页面

先按[插件入口](../SKILL.md#先读职责边界)划定职责，再执行[前端流程](../../cpr-dev-guide/references/frontend.md)

- **结构**　参照 `examples/workbench/frontend/src/api/`。业务路由归 `modules/`，宿主桥封装于 `request.ts`。Vue 用 SFC，逻辑、脚本和配置用 TypeScript。仅从 `@codex-proxy/ui` 公开入口导入，禁止跨仓引用内部源码
- **呈现**　页面只含业务内容。主副标题由 `ManagementPage` 交宿主显示，主题随宿主桥同步
- **管理请求**　隔离页经 `window.codexProxyPlugin.request` 访问已注册路由，不直接 `fetch` 宿主、读取管理 Cookie 或借用宿主 Vue 实例。响应以插件合同为准，勿默认套用 `{ code, message, data }`。无正文 GET 不声明 JSON 正文
- **模型调用**　`models.responses` 经常规请求链交付 JSON/SSE，支持取消，隐藏 Key 明文。`host.model.*` 跳过发起插件。验证本插件中间件或路由须用页面模型桥或真实客户端
- **资源**　JS、CSS、图标随包构建并声明。Vite 仅供本地预览，宿主验收须重新构建、打包、切换版本
