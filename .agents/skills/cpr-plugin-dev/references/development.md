# 插件工程、构建与交付

## 工程与依赖

| 来源 | 用途 |
| --- | --- |
| `backend/crates/gateway-plugin/sdk/` | Rust 合同、会话与能力文档 |
| `backend/apps/plugin-cli/` | `cpr-plugin package` 仅校验打包，不编译源码 |
| [codex-proxy-plugins](https://github.com/zyycn/codex-proxy-plugins) | `examples/workbench/` 能力与文本工作流示例 |
| [codex-proxy-ui](https://github.com/zyycn/codex-proxy-ui) | 可选 Vue 库、组件文档及 playground |

- **定位**　依次查用户工程、`modules/plugins`、同级仓库。遵循目标仓库约定、README、锁文件及指定工具链，按需取用示例。CLI 等能力从 SDK 合同起步
- **联调**　子模块按[源码联调](../../../../docs/development.md#源码联调)使用 source 模式与本地 SDK 验证入口，保留正式依赖及锁文件。外仓按项目约定临时链接包或 override，核实路径，禁用跨仓 `import .../src/...`
- **交付**　UI、SDK 须有可用发布版本或满足合同的固定 Git commit。禁用浮动 `main`，不擅自升级工具链或发布依赖。保留 override 时注明独立安装限制

## 复用示例

查 `codex-proxy-plugins` 根目录约定及 `examples/workbench/README.md` 对应章节。核准插件路径与平台后用 `bash scripts/package` 构建页面、Rust 二进制并打包。Node 工程位于示例 `frontend/`

| 用途 | 相对 `examples/workbench/` |
| --- | --- |
| 身份、声明、资源 | `plugin.json` |
| 会话与注册 | `backend/src/main.rs`、`backend/src/app.rs` |
| 管理接口 | `backend/src/management/` |
| 页面、主题、请求 | `frontend/src/`、`frontend/src/api/modules/` |
| 静态资源构建 | `frontend/vite.config.ts` |

派生插件须同步包名、二进制名、插件身份、扩展项 ID、注册描述和构建目标。仅保留所需依赖、资源及能力。共享环境勿照搬全请求绑定

## 构建与打包

1. 核对锁文件，新工程先生成。依项目工具链执行格式、静态检查、测试及目标平台构建。有页面时加做前端检查与生产构建，核对资源清单、路径及 MIME
2. 核准 `cpr-plugin` 路径及来源。旧 CLI 不支持清单时按[开发入口](../../../../backend/apps/plugin-cli/README.md#开发)从目标宿主源码运行，保留清单
3. 依[打包与资源映射](../../../../backend/apps/plugin-cli/README.md#打包)和 `--help` 核对参数与包内路径。资源路径相对作者清单目录。平台以运行宿主的服务器或容器为准，核实二进制架构
4. 按[产物与验证](../../../../backend/apps/plugin-cli/README.md#产物与验证)检查本次归档、摘要、版本、平台、能力和 `engines`。不跳过宿主兼容检查。发布新内容须升版

## 发布与安装来源

仅按授权执行插件仓库发布流程。核对源码提交、包内版本、平台及摘要

- GitHub Release 须上传可安装的 `.tar.gz` 或 `.tgz` 及校验文件。tag 与自动源码归档不能替代安装包
- 正式版关闭 Draft 和 Pre-release。留空标签仅查询最新稳定版，须验证查询结果。安装预发行须指定标签并允许预发行
- 多插件或多平台由用户选附件。平台、版本及兼容范围以包内清单为准。发布后从公开来源复核附件及摘要，按授权验证目标环境安装

## 验证与交付

按[插件使用](../../../../docs/plugins.md)验包、确认来源及完整信任、检查默认配置、实测业务。仅补业务必填值，不增设权限或资源向导。自动化查[插件管理 API](../../../../docs/api.md#12-插件管理)

| 实现 | 验收要点 |
| --- | --- |
| 中间件 | 匹配与未匹配、单次 `next`、未改写字节、错误及取消。流式查多帧、终态、断开。续链用真实目标客户端验证 HTTP/SSE、WS 与后续轮次 |
| 上游适配器 | 绑定、认证、代理、HTTP/SSE 或 WS 事件解析、发送状态、用量及终态。续接查 Key、账号、凭据版本与代次隔离。已发操作不得透明重放 |
| 路由、调度 | 真实入口命中与未命中。用官方客户端业务头及会话别名，验证投影不误拒、不泄露身份 |
| 生命周期、用量、WS 观察 | 实际模型请求与事件逐一对应。WS 观察须确认上游采用 WS |
| 管理页面 | 宿主入口、主副标题、明暗主题、加载、报错、管理桥请求。停用或换版后旧入口失效 |
| 入口认证、CLI | 身份与账号范围、授权缺失、取消及错误。帮助、注册、健康探测不足以验收 |
| 状态、升级 | 读写冲突、停用后再启用的状态保留、升级兼容与迁移失败。分别验证版本配置恢复与私有状态迁移。不得覆盖并发配置，版本回滚不保证数据恢复 |

安装、启用及真实请求限授权环境、客户端、模型与预算。缺授权、依赖或制品时注明未验证，忽略用例不计通过。临时账号、Key、配置限测试范围，登记并清理自建对象。严禁输出密钥、原始请求或插件 secret
