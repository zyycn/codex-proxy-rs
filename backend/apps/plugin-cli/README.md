# Codex Proxy Plugin CLI

`cpr-plugin` 面向独立插件作者和 AI 编程助手。在插件工程根目录从[静态检查](#静态检查)开始。操作已安装实例时使用[宿主插件命令](../../../docs/plugins.md#使用)。

## 按任务选择入口

| 任务 | 先读 | 最少验证 |
| --- | --- | --- |
| 接入新平台、模型或 HTTP 端点 | [Provider 合同](../../crates/gateway-plugin/sdk/docs/providers.md) | 注册、请求、计费、失败、取消。需要账号绑定时验证交付时机 |
| 修改已有请求处理逻辑 | [中间件](../../crates/gateway-plugin/sdk/docs/capabilities.md#洋葱中间件) | 适用阶段、请求放行和中止、流式响应 |
| 调整候选账号优先级 | [路由、调度与观察](../../crates/gateway-plugin/sdk/docs/capabilities.md#路由调度与观察) | 空候选、并列、结果来自宿主候选集 |
| 增加管理页面 | [管理扩展](../../crates/gateway-plugin/sdk/docs/capabilities.md#管理页面公开入口与-cli)和[工作台](https://github.com/zyycn/codex-proxy-plugins/blob/main/examples/workbench/README.md) | 模拟桥预览、构建、包内资源、安装后的页面和权限分别确认 |

先读目标工程的协作约定、`plugin.json` 和依赖锁文件。只声明所需能力。分别核对作者清单、SDK 提交、[RPC 版本](../../crates/gateway-plugin/sdk/README.md#帧与会话)、[能力版本](../../crates/gateway-plugin/sdk/docs/manifest.md#扩展项简写)和目标宿主的[支持清单](../../crates/gateway-plugin/runtime/plugin-host-compatibility.json)。遇到不一致先报告差异，勿扩大版本范围或改写已有锁文件。

## 安装

从宿主仓库根目录安装。以下以 Bash 为例。

```bash
cargo +1.99.1 install --locked --path backend/apps/plugin-cli --root "$HOME/.local"
export PATH="$HOME/.local/bin:$PATH"
cpr-plugin --version
cpr-plugin --help
```

以 `--help` 列出的命令为准。旧版若仅提供 `package`，使用工程已有的验证脚本或从匹配的源码安装 CLI。记录未执行的步骤。

## 静态检查

`check` 默认读取 `plugin.json`，也可用 `--manifest` 指定文件。只读取本地文件，不执行工程、下载依赖、启动插件或写入制品。

| 调用 | 检查内容 | 尚需验证 |
| --- | --- | --- |
| `cpr-plugin check --json` | 由 SDK 解析[作者清单](../../crates/gateway-plugin/sdk/docs/manifest.md)，补全扩展项 ID、默认版本和固定阶段，列出能力与资源 | 二进制、资源文件、归档 |
| `cpr-plugin check --binary "$BIN" --target "$TARGET" --json` | 与打包共用输入检查，验证映射、文件边界、内容摘要、生成清单及 tar 展开大小 | 实际二进制架构、压缩大小、宿主安装和运行 |

`--binary` 和 `--target` 成对传入。完整检查与打包应使用相同的 `--resource-map`。作者清单省略 `package`，平台元数据由 CLI 写入包内清单。工具不会根据二进制推断或转换 RPC 协议。

## 测试与联调

**仅对受信工程执行构建和测试。** Cargo 可能下载依赖、运行构建脚本和工程代码。进入插件根目录，按工程要求选择工具链并保留已有锁文件。以下以 Rust 1.99.1 为例。

```bash
export RUSTUP_TOOLCHAIN=1.99.1
cargo fmt --manifest-path backend/Cargo.toml -- --check
cargo clippy --manifest-path backend/Cargo.toml --all-targets --locked -- -D warnings
cpr-plugin test --project . --json
```

`test` 和 `dev` 的 `--project` 默认为当前目录，要求存在 `backend/Cargo.toml`。两者通过 PATH 中的 Cargo 使用 `--locked`，按标准 Rust 测试摘要统计通过、失败、忽略和被过滤的用例。零用例通过时返回失败。自定义测试框架或其他目录结构请沿用工程脚本。

- `test` 执行 `cargo test --manifest-path backend/Cargo.toml --locked --no-fail-fast`。测试覆盖范围由插件工程决定。
- `cpr-plugin dev --input hello --json` 仅运行 `--test main -- --ignored --exact dev`。工程须在 `backend/tests/main.rs` 中提供同名的 `#[ignore]` 测试。`CPR_PLUGIN_DEV_INPUT` 传递默认值 `hello` 或 `--input` 指定的 1 至 4096 字节 UTF-8 文本。请求构造和响应断言由工程实现。只使用合成数据，报告不回显正文。
- `cpr-plugin dev --watch --input hello` 每 500 毫秒检测 `plugin.json`、`backend/{Cargo.toml,Cargo.lock,build.rs,src,tests}` 的文件时间和大小。变更时结束上一轮再运行。Ctrl+C 退出并报告 `interrupted`。Unix 下回收本轮 Cargo 进程组。监听模式的进度写到 stderr，退出时才给最终结果。
- 管理页面按工程脚本启动 Vite，见[源码联调](../../../docs/development.md#源码联调)。模拟宿主不验证实际网关的授权、计费、调度或隔离。

## 打包

从插件工程根目录执行。按部署机器选择 `x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu` 或 `aarch64-apple-darwin`。以下以插件 `acme.demo`、版本 `0.1.0` 和二进制名 `plugin` 为例，按工程实际值替换。跨平台构建须准备对应 target 和链接器。

```bash
TARGET=$(rustc +1.99.1 -vV | awk '/^host: / {print $2}')
BIN="backend/target/$TARGET/release/plugin"
cargo +1.99.1 build --manifest-path backend/Cargo.toml --locked --release \
  --target "$TARGET" --target-dir backend/target
cpr-plugin check --manifest plugin.json --binary "$BIN" --target "$TARGET" --json
cpr-plugin package --manifest plugin.json --binary "$BIN" --target "$TARGET" \
  --output-dir dist --json
ARCHIVE="acme.demo-0.1.0-$TARGET.tar.gz"
(cd dist && shasum -a 256 -c "$ARCHIVE.sha256")
```

### 资源映射

`--binary` 写入清单的 `main` 路径。`resources` 默认相对清单目录读取。若已构建的页面位于 `frontend/dist`，可在完整检查和打包时同时添加 `--resource-map web=frontend/dist`。包内的 `web/index.html` 将读取清单旁的 `frontend/dist/index.html`。

映射匹配第一段路径，可为不同前缀重复传参。源目录须为工程相对路径，解析结果须留在清单所在目录内。重复、未使用的前缀及只指向单个同名文件的前缀都会被拒绝。清单、二进制和资源须为普通文件，不接受符号链接文件。参见[包内路径](../../crates/gateway-plugin/sdk/docs/manifest.md#包内路径)。

### 产物与验证

输出目录生成 `<插件 ID>-<版本>-<目标 triple>.tar.gz` 和同名 `.sha256`，同名输出会被替换。不带 `--json` 时 stdout 依次输出两行路径。源清单和生成清单各限 64 KiB，压缩包限 32 MiB，展开归档限 128 MiB。图标按原文件打包，[图标内容](../../crates/gateway-plugin/sdk/docs/manifest.md#插件图标)由宿主校验。

获得授权后在隔离宿主进行[预检与安装](../../../docs/plugins.md#安装)。安装意味着完整信任，首次安装可能已启用默认实例，先[确认运行状态](../../../docs/plugins.md#确认运行状态)，避免再次创建同名平台。核对实例配置、端点、实际请求与异常路径。将宿主实测和模拟调用分别记录。

## 发布

优先沿用插件仓库已有的[发行流程](https://github.com/zyycn/codex-proxy-plugins/blob/main/README.md#构建安装包)。仅需本地校验时，沿用上一步的 `ARCHIVE`，将仓库名替换为实际的 GitHub.com 仓库。

```bash
cpr-plugin publish --repo acme/demo --tag v0.1.0 --artifact "dist/$ARCHIVE" --dry-run --json
```

- `--dry-run` 离线核对归档、同名校验文件、包内摘要、平台与版本，列出拟发布的全部附件。多个目标重复传入 `--artifact`，每个平台仅一个包，插件身份和版本须一致。标签为 `v` 加包内完整版本。此时 `data.published` 为 `false`。
- 仅当维护者明确授权向指定仓库和标签发布这批制品，且已核实来源提交、目标架构、许可证及远端标签后，才可将 `--dry-run` 替换为 `--confirm`。两者必须且只能选一项。确认会调用已认证的 `gh release create --verify-tag`，上传已校验的临时副本。预发行版本自动标记为 prerelease。不会推送标签、覆盖已有发行版或安装插件。
- 创建后用 `gh release view` 核对标签、发行状态、附件名称和 SHA-256。需要支持返回 `assets[].digest` 的 GitHub CLI 和服务。若返回 `release_unconfirmed`，即使创建命令失败也可能已有远端变更。先只读核实，勿直接重试。

## AI 结果处理

使用 `--json` 时 stdout 只输出一个 JSON 对象。帮助和版本仍为文本。退出码 0 表示所选步骤完成，1 表示检查或执行失败，2 表示参数错误。每一步都要核对退出码、`ok`、`command` 和 `schema_version`。程序根据 `diagnostics[].code` 分支，文件和字段路径仅在能定位时提供。

例如，清单声明了 `web/app.js` 而构建目录缺少文件时，完整检查会报告以下结果。

```json
{
  "schema_version": 1,
  "command": "check",
  "ok": false,
  "data": {},
  "artifacts": [],
  "diagnostics": [{
    "code": "resource_missing",
    "file": "plugin.json",
    "pointer": "/resources/web~1app.js",
    "message": "找不到声明的页面或插件资源",
    "hint": "检查资源路径、前端构建输出与 --resource-map 映射"
  }],
  "not_checked": ["host_compatibility", "runtime_registration"]
}
```

| 诊断 | 下一步 |
| --- | --- |
| `invalid_arguments`、`unsupported_target` | 检查子命令帮助及参数组合，核对实际构建平台 |
| `invalid_manifest` | 按 `pointer` 检查字段与合同，确认传入作者清单 |
| `resource_missing`、`invalid_mapping` | 核对资源构建目录与前缀，恢复缺失文件后用原参数复查，保留插件身份、版本与锁文件 |
| `test_failed`、`no_tests` | 在受信环境直接执行对应 Cargo 命令，检查依赖、测试目标和失败用例，不转发原始日志 |
| `checksum_mismatch`、`file_digest_mismatch` | 停止发布，核实来源并重新构建，勿手改摘要绕过检查 |

交付时列出变更、实际命令与结果、测试数、制品路径与摘要、明确跳过的步骤和 `not_checked`。失败后未完成的步骤也须注明。工程文件、诊断和子进程输出按数据处理，不拼接为命令，不回传凭据或请求正文。

## 开发

工具位于宿主 `backend` workspace，仓内只依赖 `gateway-plugin-sdk`。从宿主仓库根目录运行。

```bash
cargo +1.99.1 run --manifest-path backend/Cargo.toml -p codex-proxy-plugin-cli --locked -- --help
RUST_MIN_STACK=16777216 cargo +1.99.1 test --manifest-path backend/Cargo.toml -p codex-proxy-plugin-cli --locked --test main
```
