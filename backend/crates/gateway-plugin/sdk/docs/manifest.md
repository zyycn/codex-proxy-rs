# 插件清单

[返回 SDK](../README.md) · [能力与回调](capabilities.md)

`Manifest` 对应包内的 `plugin.json`。本地构建器与打包 CLI 都通过 `Manifest::from_author_slice` 校验并规范化作者清单

| 字段 | 规则 |
| --- | --- |
| `publisher` + `name` | 发布者命名空间与机器短名；`plugin_id()` 派生唯一 ID，如 `acme.echo` |
| `displayName` / `author` | 人类可读名称 / 可选作者文字，不参与身份与授权 |
| `version` / `engines` | 插件业务版本 / 宿主版本范围；安装包不能使用全版本通配 `*` |
| [`contributes`](#扩展项简写) | 插件提供的扩展能力；作者可省略可推导字段 |
| `configurationSchema` / `secretFields` | 普通设置的 schema / 单独保存的敏感字段 |
| `main` / `resources` | 可执行文件与资源的[包内路径](#包内路径)、资源的 MIME 类型 |
| `state` | [私有状态](capabilities.md#状态日志与迁移)的命名空间、schema 与配额 |
| `package` | 作者清单须省略。[打包 CLI](../../../../apps/plugin-cli/README.md#打包) 填入协议版本、目标平台与文件摘要 |

直接反序列化 `Manifest` 只应用可选字段默认值。需要推导 ID 和固定阶段时使用作者清单入口。

## 包内路径

`main` 的值和 `resources` 的键均为相对于包根目录的路径。打包后，`package.files` 须包含可执行文件及所有声明资源的摘要。

- 路径至多 240 个 ASCII 字节，以 `/` 分段。每段只可含字母、数字、`-`、`_`、`.`。空段、`.`、`..`、末尾带点的段和 Windows 保留设备名（如 `CON.txt`、`LPT1`）均无效
- 根目录的 `plugin.json` 为清单保留。所有包内文件按 ASCII 大小写无关判重，文件与父目录也不得冲突。例如，`Web/logo.png` 与 `web/LOGO.PNG` 不能同时使用，`plugin.json/icon.svg` 也不能作为资源

本地构建目录与包内资源路径的映射见[打包命令](../../../../apps/plugin-cli/README.md#打包)。

## 版本与兼容

宿主实际开放的合同由 [plugin-host-compatibility.json](../../runtime/plugin-host-compatibility.json)
声明，SDK 的 `Capability::contract_versions()` 只表示 SDK 能描述的行为版本，不能代替宿主支持检查

| 版本字段 | 当前值 | 对应合同 |
| --- | --- | --- |
| `manifestVersion` / `manifest_schema_versions` | `2` | 插件清单格式 |
| `package.protocolVersion` / `protocol_versions` | `7` | 插件进程 RPC 封装，不是 OpenAI 或 xAI 的业务协议 |
| `contributes.<capability>.version` / `capabilities[].versions` | 见[扩展项简写](#扩展项简写) | 指定扩展能力的行为合同 |
| 宿主声明的 `schema_version` | `2` | 宿主兼容声明自身的格式 |

`capabilities` 使用扩展能力标识；Provider、模型和账号 ID 不属于这个集合

CLI 按 SDK 合同校验声明。安装包清单拒绝未知字段，并校验必需字段、类型与版本。进程通信见 [RPC 合同](../README.md#通信边界)，已安装元数据的读取见[制品与发布](../../../../../docs/architecture.md#制品配置与发布)

宿主版本超出 `engines.codex-proxy-rs` 范围或能力版本不匹配时，管理员可确认风险并尝试启动，确认仅对本次启动有效。包结构、文件完整性、清单格式、平台或 RPC 校验失败时无法加载

## 接口弃用

[弃用清单](../../runtime/plugin-api-deprecations.json)列出接口的弃用状态、剩余兼容窗口和作者说明。管理端和加载日志展示同一提示

兼容窗口自替代合同首次正式发布起至少覆盖 7 个后续正式版本；主版本、次版本和补丁版本各计一次，预发行与同标签重试不计。
窗口内提供适配，窗口外不保证兼容；是否使用过特定字段不改变判断，版本号差值也不能代替清单中的计数

## 扩展项简写

作者声明可以省略 `id` 和固定阶段。版本字段省略时为 `1`，其余版本必须显式声明：

| 能力 | 当前版本 |
| --- | --- |
| `middleware` | `7` |
| `scheduler` | `4` |
| `upstream_adapter` | `5` |
| `frontend_authentication`、`model_router`、`model_catalog`、`retry_policy`、`observer`、`management` | `2` |
| `command_line`、`maintenance` | `1` |

例如，仅声明管理页面、命令行和模型请求中间件：

```json
{
  "contributes": {
    "management": { "version": 2 },
    "command_line": {},
    "middleware": {
      "version": 7,
      "stages": ["request"],
      "inputFormats": ["openai"],
      "outputFormats": ["openai"]
    }
  }
}
```

默认扩展项 ID 为 `<publisher>.<name>.<capability-kebab>`。除 `middleware` 外，阶段由
capability 固定并由工具生成：

| 阶段 | 能力 |
| --- | --- |
| `authentication` / `routing` / `scheduling` | `frontend_authentication` / `model_router` / `scheduler` |
| `registration` / `retry` | `model_catalog` / `retry_policy` |
| `observation` | `observer` |
| `upstream` | `upstream_adapter` |
| `management` / `command_line` | `management` / `command_line` |
| `maintenance` | `maintenance` |

`observer` 使用一个处理器接收完成与上游 WebSocket 事件，实例绑定按 `event` 选择订阅类型；具体合同见[观察事件](capabilities.md#路由调度与观察)

`middleware` 必须从 `http`、`websocket`、`service`、`request`、`attempt`、`outbound` 中显式选择挂载；同一处理器可覆盖多个边界，协议格式等真实业务选择也不能省略。
安装清单若携带不同的固定阶段会被拒绝，而不是在加载时静默改写

`contributes.middleware` 可分别限定 HTTP 路径、模型请求正文和 WebSocket 错误。下面的插件只处理 `/v1/compress` 及其子路径上的 HTTP 请求，在 `request` 读取正文，在 `attempt` 只接收请求元数据，在 WebSocket 上只接收排队超时错误

```json
{
  "version": 7,
  "stages": ["http", "request", "attempt", "websocket"],
  "inputFormats": ["http", "openai", "websocket"],
  "outputFormats": ["http", "openai", "websocket"],
  "httpPaths": ["/v1/compress", "/v1/compress/*"],
  "omitBodyAt": ["attempt"],
  "websocketErrorCodes": ["concurrency_queue_timeout"]
}
```

- `httpPaths` 仅用于 `http` 挂载。省略时接收全部 HTTP 请求，填写时数组不能为空。每项为完整路径或通配符表达式，最长 4096 字节，见 [HTTP 入口](capabilities.md#http-入口)
- `omitBodyAt` 和 `websocketErrorCodes` 省略或填写空数组均沿用完整投递，见[模型请求与 attempt](capabilities.md#模型请求与-attempt)和[下游 WebSocket 消息](capabilities.md#下游-websocket-消息)

插件进程注册的声明须与清单一致。使用这些字段时，SDK、打包工具和 `engines.codex-proxy-rs` 指定的宿主均须支持对应清单字段

已安装且未声明路径的插件无需重新打包。升级 Rust SDK 后，若手动构造 `ContributionDeclaration`，可用 `http_paths: Default::default()` 保持原有行为，序列化时会省略该字段

## 完整信任

安装并启用插件意味着信任其全部代码和行为。插件与宿主使用相同的系统身份，可以访问数据、凭据和网络；安全由安装者承担，宿主不提供插件安全沙箱

运行模式为 `trustedProcess`。清单不接受 `permissions`，宿主回调无需声明权限。类型、期限、取消、实例 revision、事务与流资源约束均生效

## 插件图标

`icon` 可填包内路径（两种主题共用），或同时含 `light`、`dark` 路径的对象。每个文件均须在 `resources` 登记。省略 `icon` 时显示通用图标

```json
{
  "icon": "assets/icon.svg",
  "resources": {
    "assets/icon.svg": "image/svg+xml"
  }
}
```

浅色和深色主题可以使用不同格式的图片：

```json
{
  "icon": {
    "light": "assets/icon-light.svg",
    "dark": "assets/icon-dark.webp"
  },
  "resources": {
    "assets/icon-light.svg": "image/svg+xml",
    "assets/icon-dark.webp": "image/webp"
  }
}
```

文件扩展名不区分大小写，文件内容、扩展名与声明的 MIME 类型必须一致：

| 格式 | 扩展名 | `resources` 中的 MIME 类型 |
| --- | --- | --- |
| SVG | `.svg` | `image/svg+xml` |
| PNG / APNG | `.png` | `image/png` |
| JPEG | `.jpg`、`.jpeg`、`.jfif` | `image/jpeg` |
| WebP | `.webp` | `image/webp` |
| GIF | `.gif` | `image/gif` |
| ICO | `.ico` | `image/vnd.microsoft.icon` 或 `image/x-icon` |
| BMP | `.bmp` | `image/bmp` 或 `image/x-ms-bmp` |

资源要求：

- 每个图标文件不超过 512 KiB；位图宽、高各为 1–4096 像素
- GIF、APNG 和 WebP 可以包含动画，每个文件最多 256 帧，累计解码数据不超过 128 MiB
- SVG 使用 UTF-8 编码，根元素为 SVG 命名空间中的 `<svg>`，XML 节点不超过 16384 个；不使用 DTD 实体或 XML 处理指令
- SVG 保留矢量、渐变、内联样式和 data URL 内嵌图片；图标不能依赖脚本、外部图片、外部样式或外部字体

[插件 CLI](../../../../apps/plugin-cli/README.md) 打包图标，宿主在安装时校验内容。管理端通过[图标接口](../../../../../docs/api.md#图标读取)以图片展示 SVG
