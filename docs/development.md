# 开发与源码联调

除克隆外，命令均从宿主根目录执行。[协作与验收](../CONTRIBUTING.md) · [部署与运维](../deploy/README.md)

| 任务 | 入口 |
| --- | --- |
| 修改宿主前后端 | [环境与依赖](#环境与依赖) → [启动宿主](#启动宿主) |
| 定位模块与共享实现 | [源码入口](#源码入口) |
| 验证宿主改动 | [后端与前端检查](#验证宿主) · [协议联调](#协议联调) |
| 同时修改 UI 或插件 | [源码联调](#源码联调) → [启动与检查](#启动与检查) |
| 验证本地 SDK | [本地 SDK 验证](#本地-sdk-验证) |
| 提交跨仓库改动 | [编辑与提交](#编辑与提交) |

## 环境与依赖

- 后端　[Rust 工具链](../backend/rust-toolchain.toml)、PostgreSQL 16+、Redis。根目录运行 Cargo 须指定工具链和 `--manifest-path backend/Cargo.toml`
- 前端　Node.js 见 [Dockerfile](../deploy/Dockerfile)，pnpm 见各项目 `packageManager`。本地生成[管理接口契约](#管理接口契约)使用后端 Rust 工具链

```bash
git clone https://github.com/zyycn/codex-proxy-rs.git
cd codex-proxy-rs
pnpm --dir frontend install --frozen-lockfile
```

`frontend/` 管理依赖、锁文件与 ESLint。`@codex-proxy/ui` 固定 GitHub 标签或提交，锁文件记录提交、归档地址与摘要。升级时查验源码并更新锁文件

`frontend/pnpm-workspace.yaml` 的 `allowBuilds` 按仓库放行 UI 构建。pnpm 按 UI 锁文件安装并执行 `prepack` 生成 JS、CSS 与类型声明。普通 `dev`、`build`、发行 CI 及 Docker 无需子模块

## 启动宿主

1. [准备 `.runtime/` 与权限](../deploy/README.md#创建目录与配置)，保留已有 `deploy/config.yaml`。首次配置须[设置密码](../deploy/README.md#设置密码)
2. 启动 PostgreSQL（`127.0.0.1:5432`）、Redis（`127.0.0.1:6379`）和网关

```bash
docker compose -f deploy/compose.yaml up -d --wait postgres redis
cargo +1.99.1 run --config backend/apps/gateway/jemalloc.toml --manifest-path backend/Cargo.toml -p codex-proxy-rs --locked
```

Linux GNU x86_64 / aarch64 的 `cargo run` 和 `cargo build` 用 `--config` 加载[官方 jemalloc 参数](../deploy/README.md#应用空闲内存回收)。在 `backend/` 下改用 `--config apps/gateway/jemalloc.toml`，省略则用 jemalloc 默认值

迁移及初始化后执行 `curl -fsS http://127.0.0.1:8080/readyz`。数据、日志与静态资源相对路径以配置文件目录为准

另开终端启动管理端

```bash
pnpm --dir frontend dev
```

访问终端输出的地址。HTTP 经 `frontend/vite.config.ts` 代理，WebSocket 直连网关

## 验证宿主

- 后端配置[专用测试库](../backend/migrations/README.md#本地测试库)，运行[格式、Clippy 与测试](architecture.md#验证命令)。加 `-p gateway-store` 可单测该包
- 前端按[验证](../CONTRIBUTING.md#验证)执行，页面另做[界面验证](../CONTRIBUTING.md#界面验证)
- 需要测量性能时，单独运行 [Rust 基准工具](../benchmarks/README.md)。基准使用 `benchmarks/Cargo.toml` 和独立锁文件，后端常规测试与打包不会运行它。先跑 `quick` 检查环境和计费，再按变动选择 Core、Store、请求链路或持续负载。跨版本对照使用 `compare`

### 管理接口契约

维护[管理接口](api.md#管理接口)时，在所属模块更新 Rust 路由、请求与响应类型、状态码及[契约测试](../backend/crates/gateway-api/tests/support/openapi.rs)。页面从相应 API 模块调用生成的操作。新增错误时同步四套 `errors.json`

前端开发、类型检查、格式检查和构建命令会先从 Rust 导出契约，再由 Kubb 生成 `frontend/src/api/generated/`。首次运行需要编译导出工具，无需启动服务。开发服务器运行期间修改 Rust 契约后，执行以下命令刷新类型。OpenAPI JSON 通过标准输出传递，生成目录由 Git 忽略

```bash
pnpm --dir frontend contract:generate
```

单独查看 [OpenAPI 3.2.1](https://spec.openapis.org/oas/v3.2.1.html)、核对现有前端产物或运行控制面契约测试时，分别执行

```bash
cargo +1.99.1 run --manifest-path backend/Cargo.toml --locked -p gateway-api --features openapi --example admin_openapi
pnpm --dir frontend contract:check
RUST_MIN_STACK=16777216 cargo +1.99.1 test --manifest-path backend/Cargo.toml --locked -p gateway-api --features openapi --test main
```

CI 保留 `gateway-admin` 的 `admin_problems --check` 入口，运行启用 OpenAPI 的管理接口测试。前端构建同时检查四套语言的错误目录。Docker 通过 `ADMIN_OPENAPI_PATH` 传入同一份源码导出的临时 JSON，单独构建前端时也可使用该变量

核对破坏性变更时，分别从基线和待验提交导出契约，执行 `oasdiff breaking --fail-on ERR --allow-external-refs=false base.json revision.json`。基线尚无导出工具时无法比较

## 源码入口

[后端 Workspace 边界](architecture.md#3-workspace-边界) · [前端模块职责](architecture.md#34-前端模块职责) · [共享 UI 组件架构](https://github.com/zyycn/codex-proxy-ui/blob/main/docs/architecture.md)

## 协议联调

[Provider 与协议边界](architecture.md#5-provider-与协议边界) · [请求格式](api.md#3-模型数据面与模型目录)

1. 用分组和 Client Key 固定上游。OpenAI Responses 与 Messages API Key 账号分组验证
2. 分测原生及 Chat 的 JSON、SSE、工具往返、取消与错误。其他原生入口不应触发内置转换
3. 支持计数时测原生入口，另核上游账单

OpenAI TLS 测试在 nextest 追加 `-E 'package(=provider-openai) & test(transport::tls::)'`，回环采集默认 HTTP、自定义 CA 的 HTTP 及 WebSocket ClientHello

## 源码联调

宿主通过子模块联调两个独立仓库

| 目录 | 仓库与职责 |
| --- | --- |
| `frontend` / `backend` | 宿主管理端与 Rust 网关 |
| `modules/ui` | `codex-proxy-ui`，共用组件与主题 |
| `modules/plugins` | `codex-proxy-plugins`，官方插件示例 |

联调前核对提交间的接口兼容性。各仓 CI 使用锁定依赖

### 检出与安装

首次检出

```bash
git clone --recurse-submodules https://github.com/zyycn/codex-proxy-rs.git
cd codex-proxy-rs
```

已有仓库先保存子模块改动，再运行 `git submodule update --init --recursive`。宿主更新后同样对齐

安装依赖

```bash
pnpm --dir modules/ui install --frozen-lockfile
pnpm --dir frontend install --frozen-lockfile
pnpm --dir modules/plugins/examples/workbench/frontend install --frozen-lockfile
```

### 启动与检查

分终端启动

```bash
pnpm --dir frontend dev:source                            # 管理端，引用本地 UI
pnpm --dir modules/plugins/examples/workbench/frontend dev:source  # 插件页面，引用本地 UI
pnpm --dir modules/ui dev                                 # 组件库交互示例
```

管理端需[启动网关](#启动宿主)。插件独立预览使用模拟宿主桥，已安装插件修改后须重建、打包并重装

`dev:source` 要求上述子模块结构，单独检出插件用 `dev`。Vite `source` 模式下，`@codex-proxy/ui/vite` 的 `CodexProxyUI` 按 `exports` 中的 `codex-proxy-source` 映射到 `modules/ui`，统一处理共享依赖、预构建排除、文件访问与热更新

```bash
pnpm --dir frontend build:source
pnpm --dir modules/plugins/examples/workbench/frontend build:source
```

`build:source` 用 `tsconfig.source.json` 查类型。管理端输出到 `frontend/node_modules/.vite/source-dist`，示例输出到其前端的 `.vite/source-dist`，不改正式依赖、锁文件及 `dist`

### 本地 SDK 验证

插件正式 SDK 由 Cargo 锁定。验证未发布 SDK 时只在临时副本应用 patch

```bash
(
  set -e
  cpr_sdk_check_dir=$(mktemp -d)
  trap 'rm -rf "$cpr_sdk_check_dir"' EXIT
  mkdir "$cpr_sdk_check_dir/backend"
  cp modules/plugins/examples/workbench/backend/Cargo.{toml,lock} "$cpr_sdk_check_dir/backend/"
  cp -R modules/plugins/examples/workbench/backend/{src,tests} "$cpr_sdk_check_dir/backend/"
  cp modules/plugins/examples/workbench/plugin.json "$cpr_sdk_check_dir/"
  RUST_MIN_STACK=16777216 CARGO_TARGET_DIR="$PWD/backend/target/plugin-development" \
    cargo +1.99.1 test --manifest-path "$cpr_sdk_check_dir/backend/Cargo.toml" \
    --config "patch.\"https://github.com/zyycn/codex-proxy-rs.git\".gateway-plugin-sdk.path=\"$PWD/backend/crates/gateway-plugin/sdk\""
)
```

独立插件的静态检查、测试、模拟调用与打包见 [插件开发 CLI](../backend/apps/plugin-cli/README.md)。管理页面与安装后功能验证见 [Workbench 示例](https://github.com/zyycn/codex-proxy-plugins/blob/main/examples/workbench/README.md)。

## 编辑与提交

1. 子模块初始通常为 detached HEAD，先建分支，如 `git -C modules/ui switch -c feat/select`
2. 通过子模块自检和宿主联调后，在对应仓库提交、推送并合并 PR
3. 升级时，消费方固定 UI 标签或提交并更新锁文件，插件 SDK 固定到所需宿主提交
4. 宿主提交代码及远端可检出的子模块指针。更新指针不会升级依赖
