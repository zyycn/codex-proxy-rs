# 插件清单

[返回 SDK](../README.md) · [能力与回调](capabilities.md)

`plugin.json` 对应 `Manifest`。构建器与打包 CLI 用 `Manifest::from_author_slice` 校验并规范化清单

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

直接反序列化 `Manifest` 只填可选默认值，不推导 ID 或固定阶段

## 包内路径

`main` 及 `resources` 的键相对包根目录。`package.files` 须含可执行文件与全部声明资源的摘要

- 最多 240 个 ASCII 字节，`/` 分段。段内仅限字母、数字、`-`、`_`、`.`。禁用空段、`.`、`..`、末尾带点及 Windows 设备名（如 `CON.txt`、`LPT1`）
- 根目录保留 `plugin.json`。ASCII 忽略大小写判重，文件不得兼作目录。`Web/logo.png` 与 `web/LOGO.PNG` 冲突，`plugin.json/icon.svg` 非法

[构建目录与包内路径映射](../../../../apps/plugin-cli/README.md#打包)

## 版本与兼容

宿主支持范围以 [plugin-host-compatibility.json](../../runtime/plugin-host-compatibility.json) 为准。`Capability::contract_versions()` 仅列 SDK 可描述版本

| 版本字段 | 当前值 | 对应合同 |
| --- | --- | --- |
| `manifestVersion` / `manifest_schema_versions` | `2` | 插件清单格式 |
| `package.protocolVersion` / `protocol_versions` | `9` | [插件进程 RPC 封装](../README.md#帧与会话) |
| `contributes.<capability>.version` / `capabilities[].versions` | 见[扩展项简写](#扩展项简写) | 指定扩展能力的行为合同 |
| 宿主声明的 `schema_version` | `2` | 宿主兼容声明自身的格式 |

`capabilities` 只填扩展能力标识，勿填 Provider、模型或账号 ID。CLI 按 SDK 合同校验。安装清单拒绝未知字段，检查必填项、类型及版本

- 宿主超出 `engines.codex-proxy-rs` 或能力版本不符，可由管理员确认风险，仅本次尝试启动
- 结构、完整性、清单格式、平台或 [RPC](../README.md#通信边界) 校验失败则无法加载。见[制品与发布](../../../../../docs/architecture.md#制品配置与发布)

## 接口弃用

[弃用清单](../../runtime/plugin-api-deprecations.json)记录能力版本的替代合同、剩余兼容窗口与迁移方法。管理端和加载日志提示一致

- **兼容迁移**　登记时同时支持待弃用版本和替代版本，`introduced_in` 和 `last_counted_in` 填 `null`，`remaining_releases` 至少为 `7`。自替代合同首次正式发布起，继续适配至少 7 个后续正式版。主、次、补丁版本各计一次，预发行及同标签重试不计。窗口内不得删除记录、缩短期限或更换替代版。期满移除待弃用版本时须保留替代版本
- **破坏性升级**　移除清单格式、RPC 版本或未登记弃用的能力版本，须在[破坏性变更声明](../../runtime/plugin-api-breaks.json)中逐项写明来源正式版 `baseline`、合同 `contract`（`manifest`、`rpc` 或 `capability.<标识>`）、被移除的 `version`、仍支持的 `replacement_version`、原因和迁移方法。整个能力下线时替代版填 `null`。声明只对该基线生效，不能提前结束已承诺的兼容窗口

[发行入口](../../../../../release/publish)根据上游 `release/version.yaml` 的 `published` 正式通道确定基线，核对远端标签和对应提交。基线包含 `plugin-api-breaks.json` 时，预检和正式发布都会检查接口移除。无破坏性变更时清单填 `[]`。无法核实基线或缺少必要声明时停止发布。仅正式发布写回弃用清单

## 扩展项简写

可省略 `id` 和固定阶段。版本默认 `1`，其他版本须显式声明

| 能力 | 当前版本 |
| --- | --- |
| `middleware` | `7` |
| [`scheduler`](capabilities.md#账号调度) | `6` |
| `upstream_adapter` | `5` |
| `frontend_authentication`、`model_router`、`model_catalog`、`retry_policy`、`observer`、`management` | `2` |
| [`provider`](providers.md)、`command_line`、`maintenance` | `1` |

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

ID 默认 `<publisher>.<name>.<capability-kebab>`。除 `middleware` 外，工具按能力生成固定阶段

| 阶段 | 能力 |
| --- | --- |
| `authentication` / `routing` / `scheduling` | `frontend_authentication` / `model_router` / `scheduler` |
| `registration` | `model_catalog`、`provider` |
| `retry` | `retry_policy` |
| `observation` | `observer` |
| `upstream` | `upstream_adapter` |
| `management` / `command_line` | `management` / `command_line` |
| `maintenance` | `maintenance` |

`scheduler` 只支持 v6。插件清单与[调度处理器](capabilities.md#账号调度)都须符合 v6 合同

`provider` 按实例注册，无需请求绑定。实例配置须提供 `provider_id`。宿主在 `upstream` 阶段调用标准模型或[自定义端点](providers.md#自定义端点)处理器，插件可自行执行或在[注册平台](providers.md#注册平台)时声明托管出站

`observer` 共用一个处理器，按实例绑定的 `event` 订阅[完成及上游 WebSocket 事件](capabilities.md#请求观察)

`middleware` 须指定 `http`、`websocket`、`service`、`request`、`attempt` 或 `outbound`，可多选。协议格式等业务选项须明示。安装时拒绝与固定阶段不符的声明

以下示例仅在 `http` 阶段按路径筛选，匹配 `/v1/compress` 及子路径。其他阶段不受 `httpPaths` 限制。`request` 读正文，`attempt` 仅读元数据，WebSocket 只收排队超时错误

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

注册须与清单一致。SDK、打包工具及 `engines.codex-proxy-rs` 指定宿主均须支持所用字段

未声明路径的已安装插件无需重打包。升级 Rust SDK 后，手写 `ContributionDeclaration` 可用 `http_paths: Default::default()` 保持原行为，序列化时省略此字段

## 完整信任

`trustedProcess` 与宿主同系统身份，可访问数据、凭据和网络。**无安全沙箱，安装者须信任全部代码与行为**

清单不接受 `permissions`，宿主回调免权限声明。类型、期限、取消、实例 revision、事务及流资源约束仍有效。独立 Provider 的[账号与目录操作](providers.md#管理账号和目录)按实例归属和资源版本执行

## 插件图标

`icon` 可填共用路径或含 `light`、`dark` 两条路径的对象。文件均须登记在 `resources`，缺省显示通用图标

```json
{
  "icon": "assets/icon.svg",
  "resources": {
    "assets/icon.svg": "image/svg+xml"
  }
}
```

明暗主题可用不同格式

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

扩展名忽略大小写，须与内容及 MIME 类型一致

| 格式 | 扩展名 | `resources` 中的 MIME 类型 |
| --- | --- | --- |
| SVG | `.svg` | `image/svg+xml` |
| PNG / APNG | `.png` | `image/png` |
| JPEG | `.jpg`、`.jpeg`、`.jfif` | `image/jpeg` |
| WebP | `.webp` | `image/webp` |
| GIF | `.gif` | `image/gif` |
| ICO | `.ico` | `image/vnd.microsoft.icon` 或 `image/x-icon` |
| BMP | `.bmp` | `image/bmp` 或 `image/x-ms-bmp` |

资源限制

- 每个图标文件不超过 512 KiB；位图宽、高各为 1–4096 像素
- GIF、APNG 和 WebP 可以包含动画，每个文件最多 256 帧，累计解码数据不超过 128 MiB
- SVG 使用 UTF-8 编码，根元素为 SVG 命名空间中的 `<svg>`，XML 节点不超过 16384 个；不使用 DTD 实体或 XML 处理指令
- SVG 保留矢量、渐变、内联样式和 data URL 内嵌图片；图标不能依赖脚本、外部图片、外部样式或外部字体

[插件 CLI](../../../../apps/plugin-cli/README.md) 打包图标，宿主在安装时校验内容。管理端通过[图标接口](../../../../../docs/api.md#图标读取)以图片展示 SVG
