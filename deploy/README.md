# 部署与运维

在 Linux 上首次安装时，按[快速开始](../README.md#快速开始)运行脚本，然后[验证服务](#验证服务)并[接入客户端](#客户端配置)。升级已有部署时，先做[升级前检查](#升级前检查)

| 任务 | 入口 |
| --- | --- |
| 安装与启动 | [部署结构](#部署结构) · [安装脚本选项](#安装脚本选项) · [手动安装](#手动安装) · [启动](#启动) · [Windows 二进制部署](#windows-二进制部署) |
| 多节点部署 | [部署指南](cluster.md) · [单机迁入](cluster.md#单机迁入) · [启动与验收](cluster.md#启动与验收) · [扩缩容](cluster.md#变更和扩缩容) · [恢复](cluster.md#故障与恢复) |
| 接入网关 | [公网访问](#公网访问) · [URL 子路径](#url-子路径部署) · [客户端配置](#客户端配置) · [安装管理端应用](#安装管理端应用) |
| 管理账号与流量 | [运行设置](#启动后的运行设置) · [CPR 互联](#cpr-互联) · [代理](#批量维护代理) · [插件命令行](#插件命令行) · [密码轮换](#密码语义) |
| 配置服务 | [配置归属](#配置归属) · [部署时区](#部署时区) · [小内存优化](#小内存优化) · [停止与重启](#停止与重启) |
| 排查故障 | [启动与迁移](#启动等待与迁移冲突) · [登录与生图](#登录与生图排查) · [客户端时区](#时区与客户端环境信息) · [请求错误](#请求错误排查) · [日志](#日志与保留窗口) |
| 更新与恢复 | [更新镜像](#更新镜像) · [在线更新](#管理端在线更新) · [数据目录](#数据目录) · [备份与恢复](#备份与恢复) |
| 运行源码 | [开发与源码联调](../docs/development.md) · [构建镜像](#从源码构建) |

部署命令在安装目录 `codex-proxy-rs/` 执行。`deploy/` 存放 Compose 文件和配置，`.runtime/` 存放持久化数据

## 部署结构

下图为默认 Compose 的单机部署，使用 PostgreSQL 18，最低支持 16。多个实例共享业务库时使用[多节点部署](cluster.md)

```mermaid
flowchart LR
  Client[客户端 / 管理浏览器] -->|HTTPS| Proxy[反向代理]
  Proxy -->|HTTP / SSE / WebSocket| App[网关：单副本]
  App --> PG[(PostgreSQL)]
  App --> Redis[(Redis)]
  App --> Upstream[上游服务]
  App -. 数据库备份 .-> Backup[S3 / R2]
```

网关端口默认只绑定本机；数据库和 Redis 不对公网开放。插件以网关同一系统身份运行，不能作为不可信代码沙箱

## 安装脚本选项

[一键安装](../README.md#快速开始)需要当前用户能访问 Docker，并可通过 `sudo` 或 root 设置目录权限。脚本会启动网关、PostgreSQL 和 Redis，首次安装完成后输出访问地址和管理员密码

运行 `bash install.sh` 时可设置以下环境变量：

| 变量 | 用途 | 默认值 |
| --- | --- | --- |
| `INSTALL_DIR` | 安装目录，建议使用绝对路径 | 当前目录下的 `codex-proxy-rs/` |
| `CPR_RELEASE_TAG` | 指定发布标签 | 最新正式版本 |
| `ADMIN_PASSWORD` | 管理员初始密码，去除首尾空白后至少 12 个字符，不含 `$` 或控制字符，不能使用常见弱口令 | 随机生成 |

例如，将服务安装到指定目录：

```bash
INSTALL_DIR="$HOME/services/codex-proxy-rs" bash install.sh
```

重复运行时使用同一安装目录。检测到 `deploy/config.yaml` 后，[脚本](install.sh)会保留现有配置与部署文件，忽略传入的管理员密码。版本升级见[镜像升级与源码构建](#镜像升级与源码构建)

## 手动安装

Linux amd64/arm64 需要 Docker Engine、Docker Compose Plugin、curl、sha256sum 和 OpenSSL。当前用户须可访问 Docker，并能通过 `sudo` 或 root 设置目录权限

### 下载与校验

首次安装时，下载同一 Release 的部署文件并核验 SHA-256。默认使用最新正式版，也可预先设置目标标签 `CPR_RELEASE_TAG`

```bash
mkdir -p codex-proxy-rs/deploy && cd codex-proxy-rs

(
  set -e
  cd deploy
  if [ -z "${CPR_RELEASE_TAG:-}" ]; then
    release_url=$(curl -fsSL -o /dev/null -w '%{url_effective}' https://github.com/zyycn/codex-proxy-rs/releases/latest)
    CPR_RELEASE_TAG=${release_url##*/}
  fi
  for file in compose.yaml config.example.yaml checksums.txt; do
    curl -fsSL "https://github.com/zyycn/codex-proxy-rs/releases/download/$CPR_RELEASE_TAG/$file" -o "$file"
  done
  sha256sum --check --strict --ignore-missing checksums.txt
)
```

### 创建目录与配置

确认 `compose.yaml` 和 `config.example.yaml` 均显示校验成功后，创建数据目录和配置。Release 的 Compose 文件默认拉取该版本镜像

**已有 `deploy/config.yaml` 时跳过最后一条命令**，以免模板覆盖部署凭据和自定义设置

```bash
install -d -m 0750 .runtime/postgres .runtime/redis
sudo install -d -m 0770 -o "$(id -u)" -g 10001 .runtime/data .runtime/logs
sudo install -m 0640 -o "$(id -u)" -g 10001 deploy/config.example.yaml deploy/config.yaml
```

Linux 上应用容器以 `10001:10001` 运行。上述命令将应用数据和日志目录设为 `0770`，
配置设为 `0640`，均由当前用户持有、容器组 `10001` 访问。
`config.yaml` 通过 Compose `configs` 只读挂载，普通 Compose 保留宿主机文件的 UID/GID 和 mode

### 设置密码

为 PostgreSQL 与 Redis 分别生成一个密码：

```bash
openssl rand -hex 24
openssl rand -hex 24
```

把两个 48 位十六进制密码分别写入 `deploy/config.yaml` 的 `store.database.password` 和 `store.redis.password`

另行设置 `admin.default_password`，去除首尾空白后至少 12 个字符，不能使用常见弱口令或包含 `$`

PostgreSQL 与 Redis 密码统一接受 16–128 字节，不能全为空白或包含控制字符；仍须满足
各自服务端的密码策略。托管服务可使用服务商允许的高强度密码，安装脚本默认生成 48 位随机十六进制密码

Compose 通过 `config.yaml` 的凭据桥接区引用同一密码；三个值都不需要额外导出为环境变量，
数据库和 Redis 密码不能嵌入连接 URL。通过环境变量提供密码时分别使用
`CPR_DATABASE_PASSWORD` 与 `CPR_REDIS_PASSWORD`，原始密码由连接 URL 构造器编码，不要预先做 URL 编码。Compose 凭据桥接建议沿用上面的
随机十六进制密码，避免 `$` 的变量插值语义

### 独立 Provider 账号

[独立平台账号](../docs/plugins.md#独立-provider)与内置账号使用同一数据库凭据字段，部署无需另配加密密钥。账号材料以 JSON 保存，网关不做应用层加密。数据库读权限、备份、快照和恢复副本都要按含明文凭据管理

首次启用前应停流升级所有节点与 Worker，并备份数据库。回退时先停用平台、排空请求。旧程序可能把插件账号视作内置账号，必要时停机恢复到启用前的备份并核对其后的用量与账单

### 会话期限

| 会话配置 | 含义 | 配置模板 / 默认值 |
| --- | --- | --- |
| `admin.session_ttl_minutes` | 管理员续期凭据有效期，成功续期后重新计时 | 模板为 10080 分钟（7 天） |
| `admin.session_absolute_ttl_minutes` | 从登录起计算的最长有效期 | 模板及省略时均为 43200 分钟（30 天） |
| `client.session_ttl_minutes` | 密钥身份固定有效期，不随活动续期 | 默认 1440 分钟（1 天） |

管理员访问凭据最多有效 24 小时，由内部策略控制；不活动期限较短时，访问期限缩短到其四分之一，为自动续期留出窗口。
推荐使用模板中的 7 天不活动期限和 30 天最长登录期限。修改配置需重启，不能延长已建立会话的最长有效期。
浏览器会话与续期规则见[认证 API](../docs/api.md#统一登录与会话)，独立于 `/v1/*` 鉴权和限额

### Redis ACL 用户

连接已配置 ACL 用户的 Redis 时，把用户名写在 `store.redis.url` 中，密码仍单独填写：

```yaml
store:
  redis:
    url: 'redis://u1@redis-host:6379/0'
    password: &redis_password '<u1 的密码>'
```

将这两项合并到已有配置，保留其他配置和密码锚点；Redis 服务端需事先创建并授权该用户。
用户名中的 `@`、`:` 等特殊字符需要 URL 百分号编码。未填写用户名时使用 Redis 的 `default` 用户

环境变量 `CPR_REDIS_URL` 优先于 `store.redis.url`。默认 `deploy/compose.yaml` 已将它设为
`redis://redis:6379/`，使用 ACL 用户时还需把应用服务的该环境变量改为
`redis://u1@redis-host:6379/0`，其中主机名必须能从应用容器访问；只改 `config.yaml` 不会生效。
默认 Compose Redis 服务使用密码认证，不会自动创建 ACL 用户

## 启动

手动安装时，在安装目录执行下面的 Compose 命令。使用一键安装脚本的部署可直接[验证服务](#验证服务)

```bash
docker compose -f deploy/compose.yaml config --quiet
docker compose -f deploy/compose.yaml pull
docker compose -f deploy/compose.yaml up -d --no-build --wait
docker compose -f deploy/compose.yaml ps
```

不要把未脱敏的 `docker compose config` 或 `docker inspect` 输出上传到工单；它们会包含
PostgreSQL/Redis 启动密码。日常校验使用 `config --quiet`

### 验证服务

在部署主机请求 `GET /readyz`，返回 `204` 表示实例可以接收流量

```bash
curl -i http://127.0.0.1:8080/readyz
```

Consul 或负载均衡器也应使用这项就绪检查。如果路由还依赖 Docker 容器健康状态，将应用容器的 `healthcheck.test` 也指向 `/readyz`

用独立监控定期请求 `GET /healthz`，对文件日志故障、账号解冻等关键后台任务异常告警。镜像和 Compose 默认使用这项综合检查。
两个接口的状态码见[健康检查 API](../docs/api.md#2-健康检查)

`/healthz` 返回 `503` 时，失败组件与原因保存在运维错误记录中，组件为 `health`，关联标识以
`probe:` 或 `worker:` 开头。Worker 事件的错误详情包含任务状态和 `last_error`。连续相同故障去重，恢复后再次失败重新记录，
应用日志记录故障与恢复摘要。健康响应保持空正文，详情沿用有界观测队列，队列或存储故障时可能缺失

### 启动等待与迁移冲突

HTTP 在数据库迁移和初始化完成后才监听。迁移期间启动日志每 15 秒报告已等待时间，
包含执行迁移和等待迁移锁的时间，不代表完成比例；不要因暂时无法访问而反复重启。
镜像和 Compose 默认提供 5 分钟健康检查启动宽限期，探测成功后立即转为健康，无需等满宽限期。
历史数据较多时应提前延长 `healthcheck.start_period` 和部署工具的等待超时；只修改 Compose
文件不会改变已创建容器的检查配置，需要在维护窗口重新创建容器

若日志报告迁移编号缺失或校验和不一致，先核对程序版本与目标库，再按[迁移冲突排查](../backend/migrations/README.md#排查迁移冲突)比对记录

## Windows 二进制部署

发行包提供 Windows x64（`windows_amd64`）和 ARM64（`windows_arm64`）版本，按运行机器的 CPU 架构选择。
需先按[数据库版本要求](#部署结构)准备 PostgreSQL，创建数据库及用户，并确保 Redis 可访问。使用数据库备份功能时，还需将匹配服务端版本的 `pg_dump` 加入 `PATH`

从 [Release 附件](https://github.com/zyycn/codex-proxy-rs/releases) 下载对应的
`codex-proxy-rs_<version>_windows_<arch>.tar.gz`，解压后保留 `codex-proxy-rs.exe`、`web/dist`、`deploy` 和 `plugins/official` 的目录关系。
在解压后的 `codex-proxy-rs` 目录中打开 PowerShell，首次安装时创建配置：

```powershell
Copy-Item .\deploy\config.example.yaml .\deploy\config.yaml
```

编辑 `deploy/config.yaml`，填写 `store.database`、`store.redis` 的连接地址和独立密码，以及 `admin.default_password`。
密码格式沿用模板要求；将已有的 `api.asset_directory` 改为 `../web/dist`，在 `host` 下合并以下更新与重启配置：

```yaml
host:
  system_update:
    deployment_mode: binary
    self_restart_enabled: true
api:
  asset_directory: '../web/dist'
```

从安装目录启动：

```powershell
.\codex-proxy-rs.exe serve
```

启动成功后访问 `http://127.0.0.1:8080`，使用配置中的管理员账号登录；在运行终端按 `Ctrl+C` 停止服务。
官方构建支持管理端[在线更新、重启与回滚](#管理端在线更新)，安装目录与 `.runtime` 必须可写。
手动更换版本时先停止进程并备份当前发行文件，再整体替换 EXE、`web/dist` 和 `plugins/official`，
保留 `deploy/config.yaml` 与 `.runtime`，按新版本模板合并配置后重新启动

## 公网访问

Compose 默认只绑定 `127.0.0.1`。从其他设备访问时，在应用前配置反向代理，
不要把 PostgreSQL 或 Redis 暴露到公网

同源登录页的管理员与 API Key 登录都支持 HTTP 和 HTTPS 登录。反向代理应原样保留浏览器的 `Origin`，
不要清除它或改写 Cookie 的 `Secure` 属性；HTTPS 反代可以使用 HTTP 回源。
HTTP 传输不加密，公网部署仍建议使用 HTTPS。
会话 Cookie 合同见 [管理接口鉴权](../docs/api.md#管理接口)

反向代理应保留客户端发送的 `Authorization`、`x-api-key`、`x-goog-api-key`、`anthropic-version` 和 `anthropic-beta` 请求头，
支持 `/v1/responses` 的 WebSocket Upgrade，并关闭 SSE 响应缓冲。读取超时应覆盖长时间生成任务。
客户端连接网关的部署地址，不要使用前端开发服务的 `5173/dev/v1`。
Compose 与默认 `serve` 使用单副本。多副本部署需要[拆分 Gateway 和 Worker](cluster.md)，不能直接复制 Compose 网关容器

Responses 流式请求完成准入后，每 15 秒无输出会发送一次 SSE 注释保活，覆盖首个业务事件前的等待，
并设置 `X-Accel-Buffering: no` 和 `Cache-Control: no-cache, no-transform`。
反向代理仍需允许这些响应头生效；准入前的等待需要足够的读取超时。
心跳仅覆盖客户端到 CPR 的下游链路，不会延长账号出站 HTTP/SOCKS 代理的读取期限。
提前发送心跳后的状态码与错误行为见 [Responses 交付合同](../docs/api.md#容量拒绝与重试)

网关默认不限制模型请求的总执行时长。OpenAI Responses 走上游 HTTP/SSE 时，每次尝试的连接、上传、等待响应头和读取错误正文共用 300 秒。
收到成功响应头后，按 300 秒的上游流空闲超时重新计时。
`api.request_timeout_seconds` 默认 `null`，只控制 HTTP 路由返回响应前的等待，不是流式正文或 WebSocket 每轮执行的总时限。
排队、插件显式执行期限与客户端断开的边界见 [请求期限](../docs/api.md#请求期限)

OpenAI Responses 上游 WebSocket 每 25 秒发送 Ping 保活，并回应上游 Ping；Ping/Pong 写入最多等待 5 秒，
不因等待 Pong 超时主动断开。入站背压期间暂停主动 Ping，恢复后不集中补发。
下游 Responses WebSocket 每 25 秒发送 Ping，第一条未响应的 Ping 发出后 30 秒没有入站活动即断开；
接收中的消息字节、Pong 和其他有效入站消息均算活动，慢速上传不必等整帧收齐才刷新探活状态。
后续 Ping 不延长这次截止，心跳入队及写入最多等待 5 秒。两段心跳各自处理，不跨 WS 转发或转换为 SSE 事件。
心跳不重置平台设置中的“流式空闲超时”

每条已保存代理可在管理端配置“上游 WS 连接上限”，默认留空、不限制连接数。
预算限制该代理的 OpenAI Responses 上游 WS 总数，关联账号共享，包含建连中、在途、空闲及非池化连接。直连不受影响。
单机按进程计数，同一集群的 Gateway 通过 Redis 共享上限。不同部署、不同代理 URL（含认证）分别计数，共用服务商额度时需自行分配预算。
上限应按代理实际容量和其他流量设置。例如 32 槽代理可配置为 24，为 HTTP 等流量留出 8 槽。
修改上限对后续请求生效，已存在的连接继续计数；调低上限不会强制中断在途或绑定下游 WS 的连接。
预算仅覆盖宿主原生 OpenAI Responses 连接，插件自建连接及其他 HTTP/WS 流量仍需预留容量

OpenAI 上游连接池始终启用。在“平台设置 → 上游 → OpenAI → 连接池”调整参数。
“建连等待时间”（默认 800 毫秒）分别限制同一会话的并发分支等待空闲连接或代理名额的时长，以及 WS 建连期间连续无进展的时长。只有建连阶段会在 TCP 连通或收到握手数据后重新计时。
高延迟出口频繁因握手停滞回退到 HTTP/SSE 时，可适当调大该值。并发分支回退前也会等得更久。

代理满额时，新会话优先回收本机同代理的普通空闲连接，仍无空位时等待释放。远端空闲连接由持有它的 Gateway 回收。正在生成响应和绑定活跃客户端 WS 的连接继续占用容量。
同一会话中的 HTTP 并发分支会等待连接归还或代理名额释放，不会挤掉其他会话的空闲连接。等待到期仍无可用连接时，允许回退的请求改走 HTTP/SSE。
空闲回收、最大寿命和生效范围见[连接池设置](../docs/api.md#openai-websocket-连接池)

若 Codex 在压缩或长时间生成时出现 `error decoding response body`，这表示
客户端读取 HTTP 响应体失败。请结合网关请求诊断中的 `upstream.read.failed`、
`downstream.body.closed` 和反向代理日志判断断开位置，不能仅凭此消息认定是 JSON 格式错误。
SSE 注释保活用于防止传输链路空闲断开，不会重置 Codex 等待完整 SSE 事件的超时；
若报错为 `idle timeout waiting for SSE`，再检查客户端的 `stream_idle_timeout_ms`

### URL 子路径部署

源码构建可通过 `CPR_WEB_BASE_PATH` 指定前端部署前缀，默认值为 `/`。
管理端请求和生成的客户端地址沿用同一前缀，前缀以 `/` 开头和结尾，例如部署到 `https://example.com/proxy/`：

```bash
CPR_IMAGE=codex-proxy-rs:subpath CPR_WEB_BASE_PATH=/proxy/ \
  docker compose -f deploy/compose.yaml build codex-proxy-rs
CPR_IMAGE=codex-proxy-rs:subpath \
  docker compose -f deploy/compose.yaml up -d --no-build --wait codex-proxy-rs
```

直接构建前端时，默认值来自所有模式共用的 `frontend/.env`。
在不纳入 Git 的 `frontend/.env.local` 中配置以下内容，再执行 `pnpm --dir frontend build`：

```dotenv
CPR_WEB_BASE_PATH=/proxy/
```

进程环境中的同名变量优先于 env 文件，Docker 构建使用上方 Compose 构建参数。
路径在构建时确定，修改运行时环境变量或只转发路径不会改变已发布镜像中的前端资源。

后端仍按根路径提供服务，反向代理需要剥除请求前缀，并为登录和刷新 Cookie 的 `Path`、
站内根相对 `Location` 补回前缀，保证 Realtime 客户端沿返回地址连接和挂断。
以下 Caddy 示例适用于 Caddy 在宿主机、应用使用默认本机端口的部署：

```caddyfile
example.com {
    redir /proxy /proxy/ 308

    handle_path /proxy/* {
        reverse_proxy 127.0.0.1:8080 {
            header_down Set-Cookie "(?i)(;[[:space:]]*Path=)/([^;]*)" "${1}/proxy/${2}"
            # 仅改写站内根相对路径，保留外部 URL
            header_down Location "^/([^/].*)?$" "/proxy/${1}"
            flush_interval -1
        }
    }
}
```

Caddy 与应用同在容器网络时，将回源地址改为 `codex-proxy-rs:8080`。
合并到已有站点时，将子路径处理放在兜底路由之前，保留浏览器的 `Origin` 和鉴权头。
管理入口为 `/proxy/`。在[客户端配置](#客户端配置)表中，将 Base URL 的 `http://127.0.0.1:8080` 替换为 `https://example.com/proxy`

系统在线更新会替换前端资源。子路径部署在 `config.yaml` 的 `host` 下配置
`system_update.update_repository: null`，通过重新构建镜像升级。
验收时检查子页面刷新、登录续期、头像和插件资源、SSE 与 WebSocket，并保留默认根路径部署的验证。

## 客户端配置

1. 登录管理端，在「账号管理」中接入[上游账号](../docs/api.md#账号能力导入与-oauth)，用连接测试确认目标模型可用
2. 在「API密钥」中创建 Client Key。若需限定账号范围，创建密钥时选择[账号分组](../docs/api.md#6-账号分组)。未绑定分组的 Key 可使用全部符合条件的内置账号。使用[插件账号](../docs/plugins.md#独立-provider)须显式授权
3. 将 Client Key 填入客户端的 API Key 字段，按客户端自动追加的路径选择 Base URL。远程接入时，将 `http://127.0.0.1:8080` 替换为[网关的 HTTPS 地址](#公网访问)

| 客户端自动追加的路径 | Base URL（本机部署） |
| --- | --- |
| OpenAI Responses `/responses`、Chat Completions `/chat/completions` | `http://127.0.0.1:8080/v1` |
| Anthropic Messages `/v1/messages` | `http://127.0.0.1:8080` |
| Gemini GenAI `/v1beta/models/{model}:generateContent` | `http://127.0.0.1:8080` |

直接发送 HTTP 请求时，参见 [Messages 示例](../docs/api.md#messages-请求)和 [GenAI 接口与鉴权](../docs/api.md#antigravity-客户端原生生成)

在密钥列表点「使用密钥」，或在密钥用量页点「配置」，选择 Codex（OpenAI）、Grok Build（xAI）或 Antigravity 后复制配置。Codex 和 Grok Build 模板使用固定模型，可在复制后改为密钥可用的型号

[Antigravity](#antigravity) · [CC Switch](#导入-cc-switch) · [Codex 配置](#configtoml) · [生图与 WebSocket](#生图和-websocket) · [语音](#语音通话)

### Antigravity

Antigravity 桌面版与 CLI 共用 `~/.gemini/config/config.json`（Windows 为 `%USERPROFILE%\.gemini\config\config.json`）：

1. 如 CLI 仍处于 Google 账号登录状态，在 `agy` 中输入 `/logout`，回到登录选择页后按 Ctrl+C 退出
2. 在 macOS／Linux 用以下命令准备文件。将弹窗中的 JSON 写入空文件；已有配置只合并或更新顶层 `gateway`，保留 `plugins`、`sidecars`、`userSettings` 等字段

   ```sh
   mkdir -p ~/.gemini/config
   touch ~/.gemini/config/config.json
   chmod 600 ~/.gemini/config/config.json
   ```

3. `gateway.url` 填网关根地址，子路径部署保留部署前缀。使用 `genai` 时客户端会追加 `/v1beta/models`
4. 完全退出并重新打开桌面版。CLI 可用 `agy models` 查看目录，运行 `agy` 后输入 `/model` 选择模型

### 导入 CC Switch

点「导入到」后选择 CC Switch，导入当前平台的客户端配置和日／周额度查询，默认每 30 分钟刷新。密钥列表的更多菜单和密钥创建成功弹窗也支持直接导入，可在工具选择框切换平台。
Antigravity 导入为 CC Switch 的 CLI 供应商卡片，模型使用显示名 `Gemini 4 Neon (High)`，从卡片打开终端即可使用。桌面版和独立启动的 CLI 使用 [Antigravity 共享网关配置](#antigravity)。
查询地址和凭据随导入生成，在 CC Switch 中修改 Provider 的地址或 Key 后，需重新导入以同步用量查询。
导入不包含 [Codex 模板](#configtoml)中的远程压缩、异步压缩、原生生图、WebSocket 和语音设置。需要这些设置时，按模板直连 CPR，
避免 CC Switch 切换或接管后重写 Provider 配置

### config.toml

选择 OpenAI 后复制 `config.toml`。
已有配置先备份，合并后完全退出并重启 Codex。代理密钥由 Provider 配置提供，
不需要另写 `auth.json`，已有官方登录文件可以保留

Linux/macOS 默认目录为 `~/.codex/`，Windows 为 `%USERPROFILE%\.codex\`；
设置过 `CODEX_HOME` 时以该目录为准。Provider 设置应写入用户配置，不要只写到项目目录。
配置层级见 [官方配置参考](https://learn.chatgpt.com/docs/config-file/config-reference)

将模板中的地址、密钥和模型替换为实际值，确认密钥有权使用所选模型

```toml
model_provider = "OpenAI"
model = "gpt-6-luna"
review_model = "gpt-6-luna"
model_reasoning_effort = "max"
service_tier = "default"
# 语音通话控制地址
experimental_realtime_ws_base_url = "http://127.0.0.1:8080/v1"

[model_providers.OpenAI]
name = "OpenAI"
base_url = "http://127.0.0.1:8080/v1"
model_catalog_url = "http://127.0.0.1:8080/v1/models"
wire_api = "responses"
supports_websockets = false
requires_openai_auth = false
# 代理密钥
experimental_bearer_token = "<client-api-key>"

[model_providers.OpenAI.capabilities]
# V2 远程压缩
remote_compaction = "v2"

[model_providers.OpenAI.http_headers]
# 服务端托管认证
X-OpenAI-Actor-Authorization = "proxy-managed"

[features]
api_key_model_discovery = true
async_compaction = true
image_generation = true
goals = true
```

`OpenAI` 是自定义 Provider ID，大小写要与 `model_provider` 一致。合并配置时修改已有表，
不要重复添加 `[features]` 或 Provider 表。更换模型时也要检查其支持的推理强度。
密钥以明文保存，文件仅供本人读取，不要提交到 Git。接入代理不需要扩大命令沙箱的联网或文件权限

`model_catalog_url` 指向同一网关的 `/v1/models`；更换网关地址时与 `base_url` 一起修改。
该接口返回当前密钥可见的模型目录，具体格式见 [模型目录](../docs/api.md#模型目录)

V2 远程压缩通过 Responses 接口发送 `compaction_trigger`，网关和上游需支持该协议。
若 Provider ID 改为 `custom`，相应能力配置也要改到 `[model_providers.custom.capabilities]`

需要在 Codex CLI 中切换 Daybreak 时，请按 [Daybreak 命令认证指南](https://github.com/zyycn/codex-proxy-rs/wiki/Codex-CLI-切换-Daybreak) 调整配置

需要指定完整模型目录时，在账号的模型列表中导出所选 Codex 模型，并在 `config.toml` 顶层设置
`model_catalog_json = "/absolute/path/to/cpr-model-catalog.json"`。导出文件不含账号凭据；
它是一次目录快照，调整选择或上游模型能力变化后需重新导出

### 生图和 WebSocket

模板启用原生生图。Codex 可在任务需要图片时调用 `image_gen.imagegen`，
再通过代理的 Images 接口生成或编辑图片；也可以在需求中明确要求生成并使用图片。
需要支持该能力的客户端、支持图片输入的对话模型，以及有生图权限和额度的 Codex 账号。
代理不会增加上游权限，xAI 账号不能承接这些 Images 请求

生图不要求开启 WebSocket。要启用客户端 WebSocket，把当前 Provider 的
`supports_websockets` 改为 `true`，并检查反向代理是否允许 Upgrade

客户端到代理、代理到上游是两段独立连接。客户端关闭 WebSocket 后，
服务端仍可能用 WebSocket 访问上游；客户端开关不控制服务端连接池和 HTTP 回退策略。
Codex OAuth 账号的上游传输方式默认 WS；固定为 SSE 的账号不承接必须依赖 WS 的预热及连接内续接。
仅使用这类账号时，客户端保持 `supports_websockets = false`，避免先尝试 WS 再回退

### Sound 和视频工具

只配置自定义模型 Provider 时，Codex CLI 不会自动连接网关的 MCP 入口。要使用 Sound 或视频工具，
在启动 Codex 的环境中将 `CPR_KEY` 设为客户端密钥，在 `config.toml` 增加一个独立的服务表并重启客户端

```toml
[mcp_servers.cpr]
url = "http://127.0.0.1:8080/v1/openai/backend-api/ps/mcp"
bearer_token_env_var = "CPR_KEY"
```

把地址换成实际网关地址，远程连接使用 HTTPS。在 `/mcp` 中查看 `cpr` 返回的工具。
在分组管理的 OpenAI 设置中分别控制 Sound 和视频理解。无模型的 MCP 工具按[分组权限](../docs/api.md#分组功能权限)选号。
例如，让同一把 Key 的生图只走 A、Sound 只走 B，可建两个分组并同时绑定这把 Key。在图像组加入 A 并关闭声音生成，在声音组加入 B 并关闭图像生成。
Sound 需要有权限的付费 OAuth 账号，生成内容可能保存在上游账号中。工具范围和文件上传方式见
[Sound 声音生成](../docs/api.md#sound-声音生成)和[视频直传与读取](../docs/api.md#视频直传与读取)

### 语音通话

使用 `/voice` 时，将 Provider 的 `base_url`（创建通话）和顶层 `experimental_realtime_ws_base_url`（控制连接）
都设为同一网关的 `/v1`，使用同一把客户端密钥。若单独设置了 `experimental_realtime_webrtc_call_base_url`，也要指向该地址。
顶层设置写在第一个 TOML 表之前，保存后完全退出并重启 Codex

反向代理须允许 WebSocket Upgrade，Responses 的 `supports_websockets` 开关不影响语音。
若通话已创建但报 `realtime websocket handshake failed`，检查客户端日志中 `connecting realtime websocket` 的目标是否为网关

语音需要具备上游权限的 OAuth 账号。绑定分组后，请在提供语音账号的启用分组中勾选「语音通话」。
如果账号或分组使用模型白名单，还需放行实际语音模型。例如，`gpt-realtime` 按 `gpt-live-1-codex` 检查，
`gpt-live-1.1-codex` 按原名检查。音频流由客户端与上游直接传输，路由与限制见
[Codex Live 语音通话](../docs/api.md#codex-live-语音通话)

### 时区与客户端环境信息

要覆盖模型请求中的位置和时区，在管理端启用全局自定义位置，或为账号关联的代理设置位置；
代理位置优先。`host.timezone` 控制部署日历和管理端时间展示，不代替请求位置设置。
覆盖字段与环境消息识别条件见 [代理位置合同](../docs/api.md#独立代理管理--managed-proxies)

Codex 回答仍显示本机时区时，先核对请求是否使用了预期账号和代理，再区分时间上下文与工具结果：

- 使用新会话询问环境上下文中的时区，避免已有工具输出或历史回答影响判断
- 检查 `environment_context` 和 Desktop 的 `codex_apps_client_time_context` 是否满足[时间上下文识别条件](../docs/api.md#代理位置)；显式普通文本分类或非法 XML 不会被覆盖
- 若模型调用 `date` 等工具查询本机，工具结果仍反映真实系统时区，覆盖不会修改客户端操作系统

网关的请求头画像和位置覆盖不提供完整匿名化。正文与工作区 metadata 的保留范围见
[正文兼容](../docs/api.md#正文兼容)，xAI 请求不应用 OpenAI 的请求位置覆盖

Codex 客户端还有独立的出站请求。analytics 使用 `chatgpt_base_url`，可以包含真实系统类型、
系统版本和架构；模型 Provider 的 `base_url` 不改变该地址。官方发行配置默认启用 Statsig 指标，目标为
`https://ab.chatgpt.com/otlp/v1/metrics`，不由网关上游画像控制

需要关闭这两类遥测时，将以下字段合并到客户端 `config.toml`，避免重复创建已有表，完全退出并重启 Codex：

```toml
[analytics]
enabled = false

[otel]
metrics_exporter = "none"
```

这两个开关不清理模型请求中的工作目录、Git metadata、用户内容或工具结果。

### 登录与生图排查

- 仍提示登录：确认实际读取的用户配置目录、选中的 Provider 和客户端版本，再完全退出重启。
  新 Provider 使用 `requires_openai_auth = false`，不依赖本地 ChatGPT 登录
- 没有生图工具：核对 Codex 实际读取的 Provider 配置，确认 Actor 标记、`requires_openai_auth = false` 和图片输入能力，
  不只检查导出模板；CC Switch 导入不包含生图设置。客户端缓存的本地 Free 账号也可能影响工具展示。
  先备份并区分本地真实账号文件与代理密钥文件，不要直接删除全部登录状态
- 已调用生图但失败：查看服务端账号的凭据、权限、额度和请求错误，不能只凭文本对话成功判断
- `401`：检查代理密钥是否正确、是否启用；Actor 标记不能代替密钥
- 收到 `403 codex_client_required` 时，检查反向代理是否保留 `User-Agent` 和 `originator`。如需接入其他客户端，在「系统设置」的 OpenAI 客户端版本限制卡片中将「官方」切换为「全部」并保存。开关和最低版本仅对 OpenAI 生效
- `400` 且错误码为 `client_version_too_old` 或 `client_version_unavailable`：检查客户端版本及反向代理是否保留版本头，
  低于管理员设置的最低版本时需要更新客户端
  手机远程控制的版本识别范围见 [版本检查规则](../docs/api.md#codex-客户端版本检查)
- 地址包含 `5173/dev/v1`：这是开发代理地址，依赖 Vite 服务。日常使用改成后端或 HTTPS 地址；
  验证 WebSocket 时直接连接后端，当前 Vite 代理未显式开启 WebSocket 转发

## 日常管理

### 安装管理端应用

用 Chrome、Edge 等支持 PWA 的浏览器通过 HTTPS、`http://localhost` 或 `http://127.0.0.1` 访问管理端，从地址栏或浏览器菜单安装。入口是否显示取决于浏览器、访问交互及安装状态

应用在独立窗口打开首页，须联网并按原流程登录。Chrome 窗口右上角可隐藏标题栏名称，顶部空白区域仍可拖动窗口

### 启动后的运行设置

在管理端修改以下设置，保存后对新请求生效，重启不会覆盖已保存的选择：

| 设置 | 入口与边界 |
| --- | --- |
| 上游客户端身份 | 在“系统设置 → 平台设置”选择平台后编辑“客户端身份”。三个平台均可选择“透传”，保留请求携带的客户端标识和版本，缺失时不补发。Key 可独立选择透传或跟随全局设置，OpenAI Key 可独立配置[安装身份种子](../docs/api.md#key-客户端身份) |
| 并发与排队 | “系统设置 → 通用设置 → 并发与排队”分别配置 Key 与账号的排队容量和超时。账号排队失败后的处理在同页“重试与换号”中设置，见[排队规则](../docs/api.md#并发与排队) |
| 账号错误保护 | “系统设置 → 通用设置 → 错误保护”默认关闭，按[自定义规则](../docs/api.md#账号错误保护)暂停账号调度 |
| 全局请求位置 | “系统设置 → 平台设置 → OpenAI → 请求位置覆盖”，默认关闭 |
| Codex OAuth 请求国家 | “系统设置 → 平台设置 → OpenAI → 请求国家”，默认“空值”，也可选择“跟随位置”“透传”或“自定义” |
| OpenAI OAuth 同步审核模型 | “系统设置 → 平台设置 → OpenAI → 自动审批”中的“专用审核模型”默认开启，关闭后沿用客户端模型。[适用条件](../docs/api.md#guardian-审核请求) |
| 代理位置 | “代理管理”；优先于全局位置，全局关闭时仍可独立生效 |

位置覆盖只影响 OpenAI 请求中受支持的位置与时区信息，不改变上下文日期、真实出口 IP、epoch 时间戳或系统时区。
数据驻留与账号路由在“系统设置 → 平台设置 → OpenAI → 请求设置”中填写，支持自定义值，留空删除对应请求头。
字段与适用范围见 [运行设置 API](../docs/api.md#数据驻留与路由)

OAuth 续期和额度刷新等后台操作使用对应平台的全局客户端身份。全局选择透传时，后台操作使用平台默认身份。发布资料刷新不改写用户选择或 `config.yaml`，见 [Provider 客户端身份](../docs/api.md#provider-客户端身份)

### CPR 互联

在上游的「API密钥」中为专用密钥选择账号分组并开启「CPR 互联」，即可共享密钥预算、并发上限和 RPM，并按需公开账号池、账号额度和套餐信息。
共享 Key 按所选分组正常调度，包括 OAuth 和 API Key 账号。请求回到已经过的 CPR 部署时停止转发；正常链路没有固定跳数上限。转发链上的代理须保留 `X-CPR-Route` 请求头。
同库副本共用部署标记。如果从整库副本搭建独立节点，在新库执行 `UPDATE runtime_settings SET peer_routing_id = gen_random_uuid() WHERE id = 1` 后启动，以免被当作原部署

在下游导入或编辑 OpenAI API Key 账号，填写上游 API 地址和该 Key，后台自动发现 CPR 互联能力。
地址包含自定义前缀时保留完整前缀，后台在该地址下请求 `cpr/link`。
展开账号行，点击「账号额度」右上角的链环图标可手动检测 CPR 互联。识别成功后账号显示为 CPR，可在「上游额度」查看上游密钥限制和刷新额度。普通账号并发留空时跟随上游有效的正数上限。上游明确关闭共享或不支持互联时，账号显示为 API

第三方网关通过插件实现相同协议也可被识别，不按软件名称判定兼容。
上游明确返回 Key 预算耗尽时，下游暂停该账号；后续同步确认允许使用后自动恢复，普通限流冷却独立保留。
金额只供展示，缺少访问状态时不根据余额推断恢复。账号池额度观测作为 Smart 选择的参考，不能保证下一次请求成功
互联两端均须使用 CPR Link v3；协议、第三方接入与公开边界见 [CPR 互联 API](../docs/api.md#cpr-互联只读协议)

### 批量维护代理

在“代理管理 → 新增代理”切换到“批量”，每行粘贴一个完整代理 URL、`host:port` 或 `host:port:用户名:密码`，最多 100 条。
完整 URL 使用各自协议，简写使用表单选择的协议；IPv6 主机使用方括号，简写中的密码可包含冒号。
名称按前缀和输入顺序生成，请求位置继承全局设置。勾选“添加后测试”时，只测试本次成功添加的记录。
添加和测试结果合并展示，便于区分保存失败和连接测试失败

列表支持跨页选中，勾选代理后显示“批量测试”按钮，点击直接测试选中项。
测试同时检测连通性和出口地区；测试前固定实际名单，同时执行两条，结果更新到列表。
批量添加中的停止操作只阻止后续提交，已开始的请求仍会完成。
离开代理页面停止后续提交，批量进度不在刷新后保留，已保存代理和测试结果仍可在列表查询

格式错误、重复或配置冲突不覆盖已有代理，也不阻止其他条目处理。
“修改未添加项”只带回明确未添加的条目；连接测试失败的代理已经保存，可在列表中重新测试。
请求中断或结果无法确认时暂停后续提交，添加结果待确认的条目可能已保存，应先刷新列表核对，不能直接重复添加

“部署默认出口”表示跟随网关进程的环境。账号上游请求、插件受管网络和网关下载优先使用业务指定的代理，只有未指定时才读取 `HTTP_PROXY`（HTTP/WS）或 `HTTPS_PROXY`（HTTPS/WSS）。缺少对应协议的代理时使用 `ALL_PROXY`；命中 `NO_PROXY` 或没有适用的代理时直连。环境变量支持小写，大写优先。选中的代理连接失败会报错，不会回退直连。

使用 Docker Compose 时，把环境变量加到 `codex-proxy-rs` 服务已有的 `environment` 下，修改后重新创建该容器。无需修改 CPR 的 `config.yaml` 或 Docker daemon 的代理设置。例如，让网关通过代理访问外部 HTTPS 服务，同时直连公司内网域名：

```yaml
services:
  codex-proxy-rs:
    environment:
      HTTPS_PROXY: "http://proxy.example:3128"
      NO_PROXY: "localhost,127.0.0.1,::1,.corp.example"
```

创建或编辑账号时，在“出站隧道”选择部署默认出口或已保存的代理，点击右侧的“测试出口”图标。
耗时显示在对应选项右侧，悬浮可查看 IPv4 / IPv6，测试失败通过通知提示。
禁用代理时可选择「使用默认出口」或「暂停账号活动」。前者让关联的内置账号改用部署默认出口，后者停止这些账号的所有上游请求。两种方式都保留账号绑定和手动开关。重新启用代理不会开启原本手动停用的账号。独立平台跳过绑定禁用代理的账号。出口测试不保存账号设置，也不验证账号权限或额度。账号可用性使用账号连接测试

代理列表只统计内置账号。点击关联账号数量，再点击“分配账号”，搜索并跨页勾选账号后点击右上角的“分配”，一次最多 1000 个。
已使用此代理的账号不可重复选择；所选账号原有代理会被替换，凭据、分组与调度设置保留。禁用代理须先启用

### 插件命令行

使用与网关相同的工作目录和 `deploy/config.yaml`，读取制品已接受且当前已启用的插件实例：

```bash
codex-proxy-rs plugin --help
codex-proxy-rs plugin '实例ID' '命令' --help
codex-proxy-rs plugin '实例ID' '命令' --参数 '值'
```

将示例中的实例 ID、命令、参数名和值替换为插件实际提供的内容

不带子命令或使用 `serve` 时启动网关；插件命令不监听 HTTP、不启动后台任务，也不恢复或清理正在运行的
网关准入状态。顶层 `--help/--version` 不读取配置。插件帮助只读数据库，不执行迁移、登录或账号保存，
因此需要先由正常部署完成数据库初始化。stdout/stderr 专用于命令结果，宿主诊断见[日志与保留窗口](#日志与保留窗口)

参数支持 `--名称=值` 或 `--名称 值`；布尔参数可直接写 `--名称`，关闭时写 `--名称=false`。
duration 使用 `500ms`、`1m30s` 等带单位形式。参数可能进入 shell 历史和系统进程列表，不能因为插件声明
了敏感参数就认为命令行是安全的密钥输入通道；真实凭据优先使用对应插件提供的受控登录或导入入口

成功命令原样返回插件退出码与输出。命令受总期限约束，`Ctrl-C` 或终止信号会取消调用并回收插件进程。
若命令产生账号，只有成功结果才按顺序通过 Admin 保存；调用仍检查期限、实例版本和当前资源事实，
模型执行 Key 由具体调用选择，不在实例中预绑定。
部分保存后失败或取消不会自动重放，先核对账号和审计记录，再决定是否重新执行

独立仓库 `codex-proxy-plugins` 的 `examples/workbench` 提供命令行、请求处理与管理页面示例；模型相关操作会产生真实上游用量

### 密码语义

- **管理员**：`admin.default_password` 只在创建首个管理员时使用。已有管理员在「系统设置 → 通用设置 → 管理员密码」验证当前密码后修改，所有管理员会话须重新登录
- **PostgreSQL**：镜像只在空数据目录初始化时设置 `database.password`。轮换须先修改数据库用户密码，再同步更新 `config.yaml`，否则应用无法连接
- **Redis**：容器创建时读取 `redis.password`。在维护窗口更新配置并重新创建 Redis 和应用容器，保留数据目录

## 配置归属

| 位置 | 内容 | 修改方式 |
| --- | --- | --- |
| `deploy/config.yaml` | 监听、数据库/Redis 连接、部署凭据、时区、日志与可选内存分配策略等启动配置 | 从模板创建，已有部署合并修改，不覆盖原文件 |
| `deploy/compose.yaml` | 镜像、容器网络、端口、挂载、PostgreSQL 启动参数与资源限制 | 调整 Compose 并重建受影响容器 |
| [多节点进程环境变量](cluster.md#进程环境变量) | 部署身份、内部地址、密钥路径和排空时间 | 按角色配置并替换实例 |
| `frontend/.env` | 前端部署前缀 | 通过 `.env.local` 覆盖后重新构建，详见 [URL 子路径部署](#url-子路径部署) |
| PostgreSQL | 账号、Key、运行设置、上游身份、插件配置等业务数据 | 管理端或管理 API |
| 浏览器本地 | 主题和界面偏好 | 当前浏览器的主题设置 |

后端不使用 `.env` 配置文件。Compose 环境变量用于容器地址、镜像选择和构建发布；
Linux 网关的[内存分配策略](#应用空闲内存回收)可通过 `config.yaml` 的 `services.app-runtime` 覆盖。
配置加载会忽略未知字段，并在启动控制台提示字段名；不输出对应值。缺少必填字段时会指出缺项并停止启动，
已知字段的类型和取值仍需合法；可选字段省略时使用默认值

`store.pool.acquire_timeout_seconds` 默认 5 秒，控制等待 PostgreSQL 连接的时长。业务连接的
单次锁等待上限取该值与 5 秒中的较小值。调低此值会让争抢同一行或表锁的操作更早失败。
迁移和显式指定锁等待时限的事务沿用各自的设置

观测查询、统计投影、账号详情与凭据导出、请求和运维记录写入、历史清理以及备份快照共用业务连接池中的一部分名额。
从 `store.pool.max_connections` 中扣除向上取整的 20% 后，剩余名额是这些操作合计可用的上限。
例如池上限为 20 时，这些操作最多同时占用 16 条连接。请求准入和费用结算等操作仍能使用整个池。
等待名额和取连接共用一次 `store.pool.acquire_timeout_seconds` 时限。备份进程 `pg_dump` 另建连接

`store.pool.observability_timeout_seconds` 默认 120 秒，控制观测查询与统计 Worker 的操作预算，
缓存等待和统计事务的 SQL 时限沿用该配置。修改后重启应用；连接排队仍受
`store.pool.acquire_timeout_seconds` 约束，模型请求时限由 `api.request_timeout_seconds` 单独控制

后端从当前目录向上查找 `deploy/config.yaml`，相对数据、日志和静态资源路径以该文件所在目录解析

Compose 通过环境变量将监听和数据库地址设为容器内地址，并指定镜像中的静态资源目录

### 部署时区

在 `deploy/config.yaml` 设置统一的 IANA 时区，省略时默认 `Asia/Shanghai`：

```yaml
host:
  timezone: 'Asia/Shanghai'
```

支持 `UTC`、`America/New_York`、`Asia/Kathmandu` 等名称；空值、未知名称和错误类型会阻止启动，
错误指出 `host.timezone`，不输出配置值。修改后重启网关生效，二进制与 Compose 使用同一配置

管理端与 Key 用量页的时间文本由后端生成；自然日筛选、日统计、Key 限额、账号预热和备份 Cron 使用该时区。
浏览器、进程 `TZ` 和 PostgreSQL 会话时区不覆盖业务配置；Compose 的基础设施时间基准为 UTC。
上游请求身份中的位置时区仍由对应运行设置或代理配置控制，与部署时区独立

切换时区保留已打开限额窗口的 UTC 边界与用量，到期后按新时区续接；不会因重启立即清零。
备份调度从切换后的当前时刻计算未来执行点，不补跑旧时区漏过的任务，已入队任务保持原状态。
夏令时中不存在的预热或 Cron 时刻跳过，重复时刻只选较早一次。日志日期与保留规则见[日志与保留窗口](#日志与保留窗口)

## 停止与重启

收到 SIGTERM 或 SIGINT 后，实例撤销就绪，停止接收新执行和新的 WebSocket 轮次。
`CPR_DRAIN_SECONDS` 控制等待当前执行完成的时间，单机默认 0 秒，多节点默认 60 秒。期限届满后取消仍未完成的执行。
单机管理端重启沿用相同流程，多节点由[部署方替换实例](cluster.md#变更和扩缩容)。剩余连接随进程退出断开，客户端需重新连接

排空后，请求和后台任务共用 `host.worker_shutdown_timeout_seconds`（默认 30 秒）的收尾预算。
网关先保持写入队列开放，等待请求提交终态、费用和并发释放，最多等待 2 秒且不超过总预算的一半。
请求收尾完成或到时后，后台任务用剩余预算排空队列和清理资源

日志出现「请求收尾超时」时，尚未提交的写入可能丢失。若出现「后台任务收尾超时，强制终止」，
查看 `worker` 字段定位超时任务

单机费用被写入队列接管时可能尚未落库。数据库持续失败、收尾超时或强制退出时，未持久化费用和观测可能丢失。
多节点按[持久登记恢复结算](../docs/architecture.md#client-key-限额与结算)，未持久化的观测仍可能丢失

正常关闭会在后台收尾预算内释放本实例的账号并发占位，租约清理最多等待 2 秒。
强制终止、清理超时或 Redis 清理失败时，占位由最后一次续期后的 10 分钟 TTL 回收，不影响其他实例的租约

管理端重启受理后，到进程退出期间，更新、回滚和再次重启均被拒绝；可继续查询更新状态

Compose 的 `stop_grace_period` 为 75 秒，覆盖默认 30 秒后台收尾及进程清理余量。
调大排空或后台关闭预算时，也必须同步预留容器停止宽限期，否则 Docker 会在宽限期结束时 SIGKILL

## 持久化与备份

### 数据目录

Compose 将持久化数据绑定到宿主机目录

| 目录 | 内容 |
| --- | --- |
| `.runtime/data` | OpenAI 会话锚点密钥、更新状态、临时更新目录与备份暂存区 |
| `.runtime/logs` | 应用文件日志、按需启用的 OAuth 恢复记录与请求转储 |
| `.runtime/postgres` | PostgreSQL 持久化数据 |
| `.runtime/redis` | Redis AOF |

普通 `docker compose down` 不会删除这些目录。删除 `.runtime` 会永久清除本地状态

应用容器以 `10001:10001` 运行，`.runtime/data` 与 `.runtime/logs` 的顶层目录使用 `0770` 权限和 `10001` 属组。
安装脚本对这两个目录仅设置顶层所有权与权限，内部文件及私有目录保留应用创建时的所有权与权限

PostgreSQL 是账号、Client Key、运行设置、请求记录与审计的权威存储；账号 credential 按
Provider schema 以明文 JSON 保存于 PostgreSQL。Redis 只保存可重建、可过期的协调状态，例如
会话亲和、并发租约、冷却记录、进行中的 OAuth 授权与模型目录缓存

按需要保留的数据选择[业务备份或整库灾备](#备份与恢复)

### 日志与保留窗口

文件日志以时间完整性为清理依据，**没有文件数量淘汰上限**：

| 文件集 | 保留配置 | 默认完整窗口 |
| --- | --- | --- |
| 普通日志、OAuth 恢复日志 | `host.logging.file.retention_days` | 前 7 个完整自然日及当天 |
| 全量请求/响应报文 | `host.logging.request_dump_retention_days` | 最近 24 小时 |

文件名统一为 `codex-proxy-rs-<类别>.YYYY-MM-DD[.N].log[.gz]`，类别分别为
`application`、`oauth-recovery`、`request-dump`。专用 tracing target 为 `oauth_recovery` 和
`request_dump`；普通日志保留各 Rust 模块的 target，便于按模块过滤。
程序只管理上述规范名称的日志，其他命名的文件由运维手动清理。

网关直接写入 `host.logging.file.directory`，多个网关实例应配置不同目录。
插件命令共用日志开关和保留期，写入该目录下的 `cli/0/`，并发命令依次选用 `cli/1/` 等空闲目录。
命令通过文件锁独占目录，运行期间不要删除其中的 `.lock`。空闲目录下的过期日志在下次复用时清理

日志时间戳采用部署时区并携带数字偏移。普通日志与 OAuth 恢复日志按该时区的日期轮转和整组保留：例如 9 月 8 日配置 1 天，会保留 9 月 7 日全天及 9 月 8 日的所有分片，
到 9 月 9 日才允许清理 9 月 7 日，避免留下半天日志。夏令时日期允许为 23 或 25 小时。切换时区不重命名历史文件；
按文件名日期与部署时区中的实际修改日期取较近值，旧日期分片近期被写入时整组延后删除。

请求转储保留期支持正小数，按每天 24 小时换算，例如 `0.5` 为 12 小时、`0.25` 为 6 小时。
已关闭分片以最后修改时间判断过期，整片删除，不受时区或夏令时影响。
时间轮转间隔取一小时与保留期中的较小值，在下一条记录写入时触发。
实际保存时间可能长于配置值，取决于分片的最后写入时间和下次清理时机

`max_file_size_mb` 仅决定分片大小（默认 20 MiB），不决定保存时长，单条大记录不会被截断。
关闭的分片压缩为 `.log.gz`，成功压缩、同步并发布归档后才删除原文件，保留原修改时间。
启动和轮转触发清理，空闲期间过期文件可能暂时多保留。请求转储重启时新建分片，避免反复追加延后旧记录的过期点。
检索时须同时读取 `.log` 与 `.log.gz`

`host.logging.file.async_compression` 默认关闭，由写线程在轮转时完成压缩和清理。
开启后每个文件通道使用独立归档线程，写线程默认同步旧分片并切换文件后继续写入。
压缩跟不上写入时，待处理的 `.log` 会占用额外磁盘空间，正常退出也会等待归档完成。
重启时会重新处理仍在保留期内的已关闭分片

需要减少轮转时的磁盘同步等待，可在启用 `async_compression` 后设置 `host.logging.file.async_rotation: true`（默认关闭）。
写线程仍要刷新用户态缓冲和打开新文件，将旧文件交给独立线程按序同步，成功后才允许压缩或清理。
每个通道待同步队列长度为 `queue_size_mb / max_file_size_mb` 向上取整，最少 1、最多 32 个文件，另有一个正在同步的文件。
队列满时写线程等待，持续慢写仍可能触发日志拒收。后台同步失败会报告 `Unhealthy`，保留失败的原卷，本次进程后续轮转回到同步模式。
正常关闭会排空队列。异步轮转会扩大断电时未同步的数据窗口，要求每次轮转先完成磁盘同步时请保持关闭

#### 请求转储与 OAuth 恢复记录

报文开关为 `host.logging.request_dump`，默认关闭；开启时原始报文按块写入独立文件，
缓冲拒收或写入失败可能造成缺块，需结合 `file_logging` 健康状态判断完整性。
数据库请求诊断仍是有界摘要，不能用摘要事件数代替全量报文完整性

`host.logging.request_dump_ingress` 默认开启，仅在 `request_dump` 开启时生效。
设为 `false` 可跳过 `ingress.*` 的原始 HTTP 请求、响应及正文完成标记，减少重复编码和写盘。
模型请求和上游报文仍按原规则转储，入口拒绝的运维事件仍保留。
排查解码前失败、未消费的正文或入口与转发内容差异时需要开启入口转储。修改后重启生效

OAuth 恢复开关为 `host.logging.oauth_recovery`，默认关闭，与普通文件日志开关分别控制：

- 开启后，OpenAI 每次成功取得 AT 和可用 RT 时，在资料补全及数据库写入前写入独立的 `oauth-recovery` 文件集
- 该通道不受普通日志级别过滤，关闭时也不会改写到普通日志或 stdout；接收端不等待后台写入

恢复记录和请求转储含原始凭据，`.runtime/logs` 须按敏感数据控制访问和备份

#### 文件写入与健康检查

普通日志、OAuth 恢复日志和请求转储分别使用独立的非阻塞队列，共用 `host.logging.file` 下的配置，重启生效。
`queue_capacity` 限制每个队列的普通记录数（默认 4096），`queue_size_mb` 限制普通额度大小（默认 64 MiB），两者均为正整数。
写入中的记录仍占用额度，任一上限不足即拒收，WARN / ERROR 另有 512 条 / 8 MiB 预留。
管理员可通过[文件日志指标](../docs/api.md#文件日志指标)查看当前占用、峰值、拒收原因和同步耗时。
若字节额度先耗尽，单独增大条数上限无效。扩大队列会提高各通道的内存使用上限，无法消除持续过载。后台批量缓冲写文件，正常退出会排空已接收的队列并同步。
持续拥堵、超大记录或输出关闭导致的拒收会损失整条记录，所有接口均不会为日志等待；
`file_logging` 健康探针在拒收或写入/同步失败后报告 `Unhealthy`，
本次进程内恢复写入也不会清除已有缺口；压缩或清理失败报告 `Degraded`。
断电、强杀或磁盘故障可能造成日志丢失；需要恢复已删除文件时，应使用独立备份。
容量不足时不会提前删除保留窗口内日志，必须根据完整日期的压缩后实际用量规划空间，并监控磁盘余量和
健康探针。Docker stdout 的独立轮转不承担应用文件日志的完整保留承诺

## 请求错误排查

1. 先记录故障时间和时区、网关版本/提交、客户端名称与版本，以及 HTTP/SSE/WebSocket 传输。
   区分“上游返回”“网关实际响应”和“客户端终端展示”，不要只凭终端的统一文案推断根因
2. 从[响应头](../docs/api.md#响应标识与错误头)收集 `x-gateway-request-id`、`x-request-id` / `x-oai-request-id`；配置了
   `api.request_id_header` 时也记录该入口头。WebSocket 合成错误的关联头位于本条错误的 `headers`。
   在管理端错误列表按 ID 和时间搜索内置平台错误。检查平台条件并主动刷新，翻页不会推进查询时间。
   只有入口 ID 时，在应用日志中按该 ID 和时间查找 `ingress.rejected`
3. 打开错误详情，核对上游/客户端状态、发送状态、attempt、失败阶段及后续恢复关联。
   WebSocket 续写触发重放时，在「分析统计」的请求详情中切换「续写失败」和「恢复请求」，核对账号与出站缓存键。
   展开[用量对比](../docs/api.md#websocket-历史重放诊断)查看三次请求的缓存占比和未缓存输入。
   「候选请求」表示首次重放尚未确认，缺失的用量不能按零计算。
   下载诊断包作为反馈材料，先检查 `availability.gaps`、`exportTruncated` 以及尝试和时间线的完整性。
   该包包含经服务端脱敏的已存上游错误与时间线，分享前仍应检查业务内容及内部信息
4. 需要更细上下文时，在 `codex-proxy-rs-application.*.log` 及 `.log.gz` 中按网关/上游 ID
   和时间检索，结合 `attempt.started`、`attempt.failed`、`request.finished` 与 transport 阶段判断。
   **开启 `host.logging.file.enabled` 时，stdout 仅保留 `gateway_startup` 通道**；
   `docker logs` 看不到业务错误不代表没有错误。关闭普通文件日志且开启 `host.logging.stdout`
   时，普通日志才按级别输出到 stdout；专用 dump/OAuth 恢复通道不会混入
5. 查内置平台请求时，在「分析统计 → 错误」清空账号和平台筛选，按 Key 名称和时间查找。准备失败时可能已有平台但没有账号，尝试次数为零。
   插件请求请查看[对应实例](../docs/plugins.md#独立-provider)提供的记录或日志。原生[诊断导出](../docs/api.md#诊断与恢复关联)只收集内置平台请求和符合条件的独立系统事件。
   选定平台前的 Key 限流、并发拒绝和排队超时不会出现在原生用量或运维错误列表。结合客户端收到的 `429`、错误码、入口 ID 和时间检查日志。
   例如 `key_concurrency_queue_timeout` 表示等待密钥并发名额超时，请检查密钥并发限制和排队设置。
   鉴权、解析、未知路由、方法错误和执行前中间件失败等 `api/http_ingress` 事件也不进入原生列表。
   若已进入执行流程但未选定平台，按日志排查路由、权限和其他准入拒绝。
   再检查观测队列丢弃/写入失败告警及 `file_logging` 健康状态。异步投影有延迟，
   刷新后仍需核对缺口，而不是反复重放可能已发送的请求
6. 仅在上述信息不足且能够控制访问范围时临时开启 `host.logging.request_dump` 复现一次。
   `ingress.request`、`ingress.request.headers` 与 `ingress.request.body` 按入口 ID 关联原始请求，
   `ingress.response` 与对应 headers/body 记录响应；`ingress.body.finished` 的 `complete: false`
   表示正文未读完或读取失败，不能当作完整转储。网关不会为日志读取尚未消费的正文。
   转储含凭据与用户正文，应限定访问、摘取最小片段并人工脱敏；复现后关闭开关，
   按配置的保留窗口及组织的数据处理要求管理已生成文件。不要为普通请求排查开启 OAuth 恢复记录，
   也不要直接上传整个日志目录或完整转储

错误字段见[请求错误与来源](../docs/api.md#请求错误与来源)，导出内容见[诊断与恢复关联](../docs/api.md#诊断与恢复关联)。反馈时使用[接口问题反馈表单](../.github/ISSUE_TEMPLATE/api-bug-report.yml)

### 插件取文与 DNS

插件受管 HTTP 由实际运行网关的主机或容器解析 DNS，再通过所选代理或部署默认出口访问目标。插件拥有完整网络访问能力，宿主不按插件身份限制私网、回环或保留地址

域名解析失败时先核对网关运行环境的 DNS。Clash / Mihomo 的 Fake-IP 地址需要相应代理接管；无法连通时可让目标域名返回真实地址，并检查所选代理。代理失败不会自动回退直连

排障区分域名解析失败、超时、连接失败和响应读取失败，避免在日志或截图中输出真实请求头、正文及凭据

## 镜像升级与源码构建

### 升级前检查

升级到 [0072](../backend/migrations/0072_provider_task_cursors.sql) 时请[停流升级所有节点和 Worker](cluster.md#升级与回滚)。原 OpenAI 预热游标迁入按平台和任务区分的游标表，旧版本依赖的单一游标列将移除。回退须恢复兼容的数据库备份。Antigravity 的定时和重置预热默认关闭，已有 OpenAI 预热在未配置自定义内容时改用内置短问题。

升级到 [0071](../backend/migrations/0071_proxy_disabled_policy.sql) 时请[停流升级所有节点和 Worker](cluster.md#升级与回滚)。旧代理沿用部署默认出口策略。旧进程无法识别「暂停账号活动」，回退前请先停流，并确认关联账号允许使用部署默认出口。多节点通过配置通知和定期对账同步，暂停生效时间可能不同。

**升级前请检查绑定多个分组的 Key。** 以前，任一绑定分组关闭生图或协作子代理，整把 Key 都会禁用该功能。
现在只要有一个启用分组允许该功能，就能使用该组的合格账号。停用分组不再限制其他分组。若要继续对整把 Key 禁用某项功能，请在所有绑定分组中关闭它。

1. 阅读目标发行版的发布说明，核对[支持的升级通道](#版本命名与升级规则)。保存当前发行文件、部署配置及[数据库备份](#备份与恢复)。程序回滚只恢复二进制、Web 资源和官方插件目录，降级前须确认目标程序能读取数据库的[迁移记录](../backend/migrations/README.md#排查迁移冲突)
2. 从目标 Release 下载部署附件并校验摘要。对照同版 `config.example.yaml` 将所需配置合入现有 `config.yaml`，保留凭据和 Compose 自定义项
3. Compose 使用同一 Release 的 `compose.yaml`，其中固定了镜像版本。使用二进制归档时，将 `api.asset_directory` 指向归档内的 `../web/dist`。如果设置了 `host.system_update.web_dist_dir`，应指向同一静态资源目录

升级到 [0069](../backend/migrations/0069_plugin_providers.sql) 时请[停流升级](cluster.md#升级与回滚)。迁移会检查已有账号并为插件账号建立索引。平台来源、实例和业务操作从新请求开始记录，迁移不扫描或回填历史请求，也不触发统计重建。旧记录按原保留期清理，按实例或业务操作筛选时不命中

升级到 [0070](../backend/migrations/0070_diagnostic_trace_zstd.sql) 时请[停流并排空旧进程](cluster.md#升级与回滚)。**这一步永久删除原诊断快照**，保留请求记录、用量和费用。需要留存旧诊断时请提前单独导出，业务备份不含请求明细。迁移需要排他锁，不扫描或重写请求表，也不立即回收旧快照的磁盘占用。

迁移会重建 `model_request_observations`。如有自定义依赖视图或单独授权，升级前保存定义和授权，移除依赖后按新结构恢复。在线预检如报告该视图结构冲突，先核对迁移历史、字段和类型。如果唯一差异是 `service_tier` 的列序，可使用新版程序停流执行 `migrate`。其他差异请按[迁移冲突排查](../backend/migrations/README.md#排查迁移冲突)处理

若库中有 OpenAI SIWC 账号，升级时会将账号、分组关系和账号排班移入 `retired_openai_siwc_accounts`。归档和备份含凭据，须按生产库权限保护。分组及 Key 绑定保留。若需继续使用，请重新授权 Codex OAuth 账号并加入对应分组

### 更新镜像

更新部署文件后，从安装目录拉取目标版本镜像并重建应用容器：

```bash
docker compose -f deploy/compose.yaml pull codex-proxy-rs
docker compose -f deploy/compose.yaml up -d --no-build --wait codex-proxy-rs
```

待 `GET /readyz` 返回 `204` 后，通过 `GET /api/admin/system/version` 核对运行中的版本与提交号。

### 从源码构建

源码构建需要克隆源码仓库并准备配置与数据目录，构建过程自动准备前端依赖，无需初始化子模块或准备额外 build context。以下命令从仓库根目录执行：

```bash
docker compose -f deploy/compose.yaml build codex-proxy-rs
docker compose -f deploy/compose.yaml up -d --no-build --wait
```

要在版本接口查看源码版本、提交号和构建时间，可用以下命令替换上面的构建步骤，再启动容器：

```bash
CPR_VERSION="$(ruby -ryaml -e 'puts YAML.load_file("release/version.yaml").fetch("version").delete_prefix("v")')" \
CPR_GIT_SHA="$(git rev-parse HEAD)" \
CPR_BUILD_TIME="$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
docker compose -f deploy/compose.yaml build codex-proxy-rs
```

### 版本命名与升级规则

侧栏按运行通道提示更新。「系统更新」弹窗默认使用该通道，可临时切换，检查不会触发下载或安装。预发行编号 `N` 从 1 开始递增。官方发行版本号只采用下表格式，Git tag 加前缀 `v`，镜像直接使用版本号

| 通道 | 命名示例 | 接收的版本 |
| --- | --- | --- |
| Stable | `X.Y.Z` | 正式版 |
| RC | `X.Y.Z-rc.N` | RC、正式版 |
| Beta | `X.Y.Z-beta.N` | Beta、RC、正式版 |
| Alpha | `X.Y.Z-alpha.N` | Alpha、Beta、RC、正式版 |
| Exp | `X.Y.Z-exp.N` | 同一轮实验中编号更高的 exp，仅实验实例可选 |

普通通道只接受同一大版本内、按 SemVer 高于运行版本的候选，比较时忽略构建元数据 `+...`。预发行标签不覆盖 GitHub Latest 或镜像 `latest`。下载、安装或待重启期间不能切换通道

Exp 只接受相同 `X.Y.Z` 的更高实验编号。跨实验线或从 exp 转至普通发行线，先备份，再将需要的业务数据迁至独立目标库。跨大版本的部署要求见[迁移冻结规则](../backend/migrations/README.md#冻结规则)

更新器读取更新仓库 `main` 分支 `release/version.yaml` 的 `published`，再按精确标签检查公开 Release 的平台包与校验文件。自定义仓库须提供这三项。检查不需要 GitHub 令牌；遇到限流可稍后重试或从[发行页](https://github.com/zyycn/codex-proxy-rs/releases)手动下载

### 管理端在线更新

多节点部署关闭管理端的更新、回滚和重启功能，由部署方按[变更和扩缩容](cluster.md#变更和扩缩容)替换实例

在线更新支持 **v3.18.1** 及以上的官方构建，目标版本须符合[升级通道规则](#版本命名与升级规则)。非官方构建显示不支持的原因。无法在线更新时，使用完整发行包或镜像[手动部署](#升级前检查)

1. 在「系统更新」点击「检查更新」，对照「当前版本」与「通道最新」。通道版本较低时仍显示版本号，并提示无可用更新
2. 有可用版本时点击「下载更新」，在操作日志中查看下载、校验与安装进度
3. 安装完成后核对待生效版本，点击「重启服务」。目标版本变化或插件不兼容时须再次确认

重启会中断在途请求，服务恢复后页面自动刷新。没有待生效版本时也可单独重启。未启用在线重启时按钮不可用

#### 手动部署与回滚

手动更换镜像或程序后，更新器按实际安装文件判断是否需要重启。运行期间检测到外部文件变动或文件缺失时，核对完整发行包并重启服务后再检查

在线回滚需要完整备份且文件指纹与记录一致。缺少指纹、备份被替换或丢失时，更新器保留现有文件，须手动恢复经核实的发行包

#### 二进制与 Compose 配置

直接运行二进制时，若未设置 `CPR_ENABLE_SELF_RESTART=true`，管理端自重启默认关闭。
在现有 `deploy/config.yaml` 的 `host` 下合并以下配置：

```yaml
host:
  system_update:
    deployment_mode: binary
    self_restart_enabled: true
    executable_path: '/opt/codex-proxy-rs/codex-proxy-rs'
```

`executable_path` 为可选项：未指定时，服务在启动时解析并固定当前程序路径；
显式配置时，将示例改为实际程序的绝对路径。`self_restart_enabled` 控制管理端的在线重启；
修改配置后需手动重启当前服务一次才会生效。
以上三个字段也可分别通过 `CPR_DEPLOYMENT_MODE`、`CPR_ENABLE_SELF_RESTART` 和 `CPR_UPDATE_EXE_PATH` 设置，
YAML 中显式配置的值优先于对应环境变量

Compose 提供以下在线更新运行参数：

- `CPR_UPDATE_REPOSITORY`：只接受 `owner/repository`；默认 `zyycn/codex-proxy-rs`
- `CPR_GITHUB_API_BASE`：正式环境必须为 `https://api.github.com/repos`
- `CPR_UPDATE_EXE_PATH`、`CPR_WEB_DIST_DIR`：分别指向容器内二进制和前端静态目录；
  `CPR_WEB_DIST_DIR` 同时供页面服务与更新器使用，相对路径以 `deploy/config.yaml` 所在目录为基准
- 更新临时目录、状态文件和锁文件默认由 `host.runtime_data_dir` 派生；
  `CPR_UPDATE_TEMP_DIR`、`CPR_UPDATE_STATE_FILE`、`CPR_UPDATE_LOCK_FILE` 仅用于显式覆盖
- `CPR_ENABLE_SELF_RESTART=true`：更新或回滚完成后允许管理端请求重启；Docker 进程退出后由
  Compose 的 `restart: unless-stopped` 拉起新进程

管理端自重启遵循统一的[停止与重启](#停止与重启)策略，客户端需在新进程完成迁移与初始化后重新连接

#### 安装校验与状态文件

Release 必须提供当前 OS/架构的 `codex-proxy-rs_<version>_<os>_<arch>.tar.gz` 与 `checksums.txt`。
服务在下载安装包前复核通道、目标版本及下载地址并取得 SHA-256，校验文件大小、摘要、归档路径和发行身份；
文件替换前还会[只读检查数据库](../backend/migrations/README.md#在线升级预检)。如果迁移清单缺失、记录不匹配、结构差异无法识别或检查超时，更新停止，现有程序和备份保持原样。根据更新进度中的错误核对迁移编号和对象，切勿手工改写迁移校验和。命中已登记修复时，目标程序会在启动迁移时重新核对并执行修复。

后续安装与重启不依赖 GitHub。文件替换失败时恢复整组发行文件，成功后保留 `*.backup` 供管理端回滚。文件回滚不会撤销已提交的数据库迁移。
更新状态和跨进程锁可在以下位置排查：

```text
.runtime/data/update-state.json
.runtime/data/update.lock
.runtime/data/update-tmp/
```

### 插件兼容与发行目录

教学示例在 `codex-proxy-plugins` 独立构建和发布，通过[插件管理](../docs/plugins.md)安装。
宿主发行物不内置插件，包含用于兼容检查的封口清单

| 文件或目录 | 用途 |
| --- | --- |
| `plugins/official/plugin-release-manifest.json` | 随平台安装包和镜像分发，记录宿主版本、提交与支持的插件合同 |
| 可执行文件同目录的 `plugins/official` | 随受信宿主发行物部署的只读目录，与二进制、Web 资源成套更新或恢复 |

- 更新和回滚时校验发行身份。插件版本不兼容仍可安装，重启前列出受影响的插件和原因，由管理员确认。并发配置变更阻止切换，文件替换失败或取消时恢复整组文件
- 非空官方清单中的包经身份、平台和摘要校验后幂等导入；导入不确认信任、不创建配置、不启用，也不删除旧包。管理员确认信任后才执行默认配置流程；重复摘要保留首次安装出处
- `sealed` 是构建封口标记，不是密码学签名。普通上传、URL 或 GitHub 安装不能获得 `builtin` 身份，独立教学示例也不例外

所有部署在启动时检查插件兼容性。不兼容实例保持未启动，保留配置、绑定、密钥和私有数据。原生认证继续执行，插件提供的认证和拦截不生效。可确认的版本风险与须更换包的错误见[插件故障处理](../docs/plugins.md#故障处理)

部署须保留完整的二进制、Web 资源与官方插件目录；不要手动修改制品元数据或迁移 checksum 绕过校验。
插件安装包必须匹配宿主 OS 和架构，部署前需验证目标平台的插件运行与上游调用，不能只以打包成功判断可用

## 备份与恢复

| 需要保留的内容 | 备份方式 |
| --- | --- |
| 账号、Key、设置、插件、已用额度与用量汇总 | 管理端 S3/R2 业务备份，或由已安装的备份插件保存业务归档 |
| 完整请求、诊断和审计历史 | PostgreSQL 整库备份、基础备份与 WAL 归档，或停库后备份 `.runtime/postgres` |
| 部署配置与凭据 | 单独备份 `deploy/config.yaml` 及 Compose 自定义配置 |
| 应用日志与已启用的 OAuth 恢复记录 | 单独备份 `.runtime/logs`，不包含在数据库归档中 |
| 会话锚点与节点运行文件 | 按需备份 `.runtime/data` |
| 短期协调状态 | 按需备份 `.runtime/redis`，数据库冷恢复时使用空 Redis |

OpenAI 主动额度重置卡及消费结果由上游持有，不属于本地备份内容

数据库、配置、插件敏感设置和 OAuth 恢复日志均按凭据保护

### 备份内容与限制

业务归档 `.sql.gz` 保留网关所用 PostgreSQL schema 的结构、迁移记录和业务数据。Key 当前日、周的限额边界与已用额度随库恢复。请求明细、运维与审计日志、逐请求费用去重记录和可重建的统计明细不在归档内

原生用量按平台保留已发布的 UTC 小时汇总，包含请求数、成功与失败数、Token 和实际费用。异步统计尚未处理的请求以及已清理并撤销的历史用量不计入。统计重建期间须等待就绪后重试

恢复后，[管理端用量](../docs/api.md#用量查询范围)沿用内置平台范围。插件显式按平台或全局查询时可计入对应的历史汇总。原生汇总不含实例、业务操作、模型、Key 或账号维度。需要按这些条件查询历史用量、查看请求详情或分析延迟时，使用整库灾备。插件自行写入的聚合贡献按原维度保留

插件包体、下载凭据、制品接受记录、配置、绑定与私有状态均存于 PostgreSQL。备份须一并保留共用账号和出站代理。单个插件包体上限为 32 MiB，计入数据库与备份容量；冷启动时可从库中重新解包

- 官方运行镜像内置与 Compose 数据库服务版本一致的 `pg_dump`，无需额外安装。
  自行替换 PostgreSQL 版本时，应同步核对备份工具版本
- 备份暂存目录为 `host.runtime_data_dir/backup-staging`；Compose 默认对应
  `/app/.runtime/data/backup-staging`，由 `.runtime/data` 卷持久化，权限 `0700`（仅 `cpr`
  用户可读写）。每次导出流式压缩并暂存一份归档。内置备份和插件导出可以并行，部署卷须按同时存在的归档总量预留空间
- [插件导出](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#业务归档)也需要匹配的 `pg_dump`。管理审计中的 `backup.archive_exported` 表示宿主已生成归档，上传结果和保留期限请在插件中核对
- S3/R2 存储、Cron 计划、保留策略与备份记录都保存在 PostgreSQL，备份记录在删除成功后移除。
  人工创建和删除操作写入管理审计，自动保留清理不生成管理员操作审计
- 手工备份的 `expiresInDays` 在创建时生成独立 `expires_at`；计划备份按当前 `retentionDays` 生成
  `expires_at`，并同时受 `retentionCount` 清理规则约束。到期只进入删除流程，不构成在线恢复点

### 人工恢复数据库

多节点部署还需按[协调状态恢复流程](cluster.md#故障与恢复)隔离旧写入方并核对 Redis 代次。已绑定的数据库直接使用空 Redis 启动会被拒绝

1. 备份当前数据库并停止网关。准备独立空目标库，以该库所有者或有权移除空 schema 并重建其中对象的账号恢复。保留原数据库、部署配置与归档，直至验收完成
2. 从备份记录取得 SHA-256，与压缩文件的 `sha256sum backup.sql.gz` 输出比对。摘要一致且 `gzip -t backup.sql.gz` 成功后，用与 PostgreSQL 版本匹配的 `psql` 将归档作为单个事务恢复。替换示例中的数据库地址、名称、用户和文件名，按提示输入密码

   ```bash
   set -o pipefail
   gzip -dc backup.sql.gz | psql -X --file=- --single-transaction --set=ON_ERROR_STOP=1 --password \
     --dbname='postgresql://restore_user@127.0.0.1:5432/restore_db'
   ```

3. 应用保持停止，核对目标库的业务数据及[迁移记录](../backend/migrations/README.md#排查迁移冲突)。禁用快照中的旧计划，检查备份任务状态（`queued`、`dumping`、`uploading`、`deleting`）、调度游标和到期清理条件。按目标库实际情况处理会继续执行或删除远端对象的记录。仅禁用计划仍会运行任务恢复与到期删除
4. 确认旧任务和清理策略安全后，将网关指向目标库，以空 Redis 和空插件解包缓存冷启动。逐一核对启用实例的包摘要与平台、制品接受状态、配置与绑定、账号引用和私有状态版本，执行实际插件操作。核对 Key 限额窗口与用量汇总，验证 S3 连接后恢复计划，再接入业务流量

后台任务与恢复顺序见[数据库恢复](../docs/architecture.md#数据库恢复)

## 小内存优化

1 GB 内存、网关与 PostgreSQL / Redis 同机、低并发部署可从本节参数开始评估。
这些值是调优起点，不是整机内存上限或容量保证；先记录实际负载下的内存峰值，优先缩小数据库连接池和缓冲，再按需调整 Redis 与应用空闲内存回收

| 调整对象 | 配置入口 | 生效方式 |
| --- | --- | --- |
| 应用空闲内存回收 | `config.yaml` → `services.app-runtime.environment._RJEM_MALLOC_CONF` | 重建应用容器 |
| 应用 PostgreSQL 连接池 | `config.yaml` → `store.pool.max_connections` | 重启应用；Compose 可按下文重建 |
| PostgreSQL 内存与连接预算 | `compose.yaml` → `services.postgres.command` | 重建 PostgreSQL 容器 |
| Redis 持久化与内存预算 | `config.yaml` → `services.redis-credentials.command` | 重建 Redis 容器 |

以下 YAML 片段合并到已有节点，不要重复创建顶层 `store` / `services`，也不要覆盖凭据、挂载和健康检查。
这些参数没有管理端热更新入口；二进制部署沿用 `store.pool`，PostgreSQL / Redis 参数则配置到各自服务的配置文件或启动命令，应用不会读取 `services` 桥接区来修改外部数据库

### 应用空闲内存回收

官方 Linux amd64 / arm64 网关在编译时接入 [jemalloc](https://github.com/tikv/jemallocator)。镜像和独立二进制共用[网关的 jemalloc 配置](../backend/apps/gateway/jemalloc.toml)，无需安装共享库或设置 `LD_PRELOAD`。macOS 和 Windows 继续使用系统分配器。

- `narenas:4` 限制自动分配的 arena 数量，减少分散的空闲块。高并发下应同时观察 CPU 和请求延迟
- `background_thread:true` 开启后台回收。`dirty_decay_ms:50` 和 `muzzy_decay_ms:50` 控制两类空闲页的渐进回收时间，单位为毫秒。缩短时间可能增加 CPU 开销
- `thp:never` 让 jemalloc 对其管理的用户数据映射禁用透明大页，宿主机和线程栈的策略不变

默认保留 `deploy/config.yaml` 中的 `services.app-runtime.environment: {}`。需要调整时，使用 `_RJEM_MALLOC_CONF` 覆盖指定参数，保留其他环境变量。
例如高并发部署想对比分配区数量对延迟的影响，可试用以下配置

```yaml
services:
  app-runtime:
    environment:
      _RJEM_MALLOC_CONF: 'narenas:8'
```

删除该变量即可恢复编译时默认值。直接运行二进制时可用 `_RJEM_MALLOC_CONF='narenas:8' ./codex-proxy-rs`。
变量在进程启动时读取，管理端不支持热更新。`GLIBC_TUNABLES` 中的 `glibc.malloc.*` 只影响使用 glibc 分配的代码。
仅为网关 Rust 堆设置的旧参数可移除，保留其他用途的参数。

更改 Compose 环境变量后校验并重建应用容器。只重启容器或在线更新二进制不会刷新容器环境

```bash
docker compose -f deploy/compose.yaml config --quiet
docker compose -f deploy/compose.yaml up -d --no-build --no-deps --force-recreate --wait codex-proxy-rs
```

这些[分配器参数](https://jemalloc.net/jemalloc.3.html)不设置进程内存上限，也不会释放仍由请求或连接持有的缓冲。
在相同请求大小和并发下，比较网关 `/proc/<pid>/smaps_rollup` 中的 `Anonymous`、`AnonHugePages` 和 `Rss`，
分别记录负载期间和停流后相同时间点的数据，同时观察 CPU 和请求延迟。

### PostgreSQL 与应用连接池

在 `deploy/config.yaml` 的 `store` 下设置连接池上限，未列出的池参数保留默认值：

```yaml
store:
  pool:
    max_connections: 5
```

应用默认上限为 20，允许的最小值为 2；降低上限可以限制实际数据库连接数，但也会增加请求、后台写入与管理查询之间的等待。
如果出现连接获取超时，应结合数据库负载调大池容量，不要仅延长等待时间

统计 Worker 重算分组时，若临时文件写入较多且数据库有内存余量，可在 `store.pool` 下设置 `analytics_projection_work_mem_mb: 8`（单位 MB）。
默认省略，沿用 PostgreSQL 的 `work_mem`；显式设置仅影响增量投影和历史回填所在的事务，队列确认、整桶重建和在线查询继续沿用原值

将 `deploy/compose.yaml` 中 `services.postgres.command` 替换为以下列表，保留 UTC 参数：

```yaml
command:
  - postgres
  - -c
  - timezone=UTC
  - -c
  - log_timezone=UTC
  - -c
  - shared_buffers=64MB
  - -c
  - max_connections=30
  - -c
  - work_mem=2MB
  - -c
  - maintenance_work_mem=32MB
  - -c
  - autovacuum_work_mem=16MB
  - -c
  - max_parallel_workers_per_gather=0
```

`shared_buffers` 缩小共享缓冲；服务端 `max_connections` 限制整个数据库的连接数，应覆盖所有应用池，并为备份、维护和其他客户端留余量。
它与应用连接池上限是两个配置，调小服务端上限不会主动回收应用池里的空闲连接

`work_mem` 是每个排序或哈希操作的基础预算，哈希还受 `hash_mem_multiplier` 影响，一条 SQL 可以同时使用多份预算。
`maintenance_work_mem` 限制维护操作内存，`autovacuum_work_mem` 按自动清理进程分别计；保持自动清理开启。
关闭并行查询、缩小这些预算可能增加临时文件 I/O，并延长统计、索引创建与维护时间

参数定义见 [PostgreSQL 18 内存与并行查询](https://www.postgresql.org/docs/18/runtime-config-resource.html)和[连接设置](https://www.postgresql.org/docs/18/runtime-config-connection.html)

### Redis 持久化与内存预算

Redis 会短期保存 OpenAI 账号的 Cloudflare Cookie。按敏感数据保护 Redis 访问和持久化文件。缓存过期后由后续上游响应重新建立，网关不会从 PostgreSQL 回填。详见[状态所有权](../docs/architecture.md#8-状态所有权)

项目默认开启 AOF，未显式设置 `maxmemory` 和定时 RDB 快照规则。
小内存部署可保留 AOF，关闭定时 RDB 快照以减少快照期间的 fork / 写时复制峰值；代价是少一份独立的 RDB 快照，AOF 重写仍需要预留额外内存

在已有 `deploy/config.yaml` 中替换 `services.redis-credentials.command`，复用同一文件内的密码锚点，保留该服务的 `healthcheck`：

```yaml
services:
  redis-credentials:
    command:
      - redis-server
      - --appendonly
      - 'yes'
      - --save
      - ''
      - --requirepass
      - *redis_password
      # 当前用量和负载峰值明显低于 64 MiB 时，再取消以下注释
      # - --maxmemory
      # - 64mb
      # - --maxmemory-policy
      # - noeviction
```

`--save` 后的空字符串必须保留，它表示关闭定时快照。持久化取舍见 [Redis 文档](https://redis.io/docs/latest/operate/oss_and_stack/management/persistence/)

设置内存上限前先查看 `INFO memory` 的 `used_memory`、`used_memory_peak` 和 `used_memory_rss`，为业务增长、分配器和持久化峰值留余量。
`maxmemory 64mb` 只是可选起点，未达到上限时不会因此降低 RSS，也不是进程或容器的总内存上限。
达到上限后，`noeviction` 会拒绝需要增加内存的写入，可能影响登录与请求调度，应调大预算或减少负载

Redis 保存租约、冷却和登录会话等[协调状态](../docs/architecture.md#8-状态所有权)，不要使用 `allkeys-lru`、`volatile-lru` 等提前淘汰键的策略。
预算与策略定义见 [Redis 内存限制](https://redis.io/docs/latest/develop/reference/eviction/)

### 使配置生效与检查效果

只调整应用配置时，按[应用空闲内存回收](#应用空闲内存回收)中的命令重建应用容器。
调整 PostgreSQL / Redis 启动参数需要短暂停服，在维护窗口执行；只改其中一个服务时，数据库重建命令只列出该服务：

```bash
docker compose -f deploy/compose.yaml config --quiet
docker compose -f deploy/compose.yaml stop codex-proxy-rs
docker compose -f deploy/compose.yaml up -d --no-build --no-deps --force-recreate --wait postgres redis
docker compose -f deploy/compose.yaml up -d --no-build --no-deps --force-recreate --wait codex-proxy-rs
```

数据库健康检查通过后再执行最后一条命令；`restart` 不会更新容器启动命令或环境变量。
外部数据库需通过其管理方式应用参数，不能用本地 Compose 命令代替

通过交互提示输入对应数据库密码，核对实际生效值与内存占用，避免将密码写入命令行：

```bash
docker compose -f deploy/compose.yaml exec postgres psql -U codex_proxy -d codex_proxy -W \
  -c 'SHOW shared_buffers; SHOW max_connections; SHOW work_mem; SHOW maintenance_work_mem; SHOW autovacuum_work_mem; SHOW max_parallel_workers_per_gather;'
docker compose -f deploy/compose.yaml exec redis redis-cli --askpass CONFIG GET appendonly save maxmemory maxmemory-policy
docker compose -f deploy/compose.yaml exec redis redis-cli --askpass INFO memory
docker compose -f deploy/compose.yaml stats --no-stream
```

在相同负载下比较空闲、请求峰值与后台统计 / 维护期间的占用，并检查实际模型请求、管理查询是否正常，有无连接获取超时、Redis OOM 或容器重启。
不要把 PostgreSQL 各进程的 RSS 直接相加，共享页会重复计数；容器文件缓存也应与匿名内存区分。
容器硬内存上限不能代替这些预算，过紧会导致 OOM；需要回退时恢复调整前的参数，按同样流程重建对应容器

## 本地开发

源码环境、前后端启动与组件库联调见 [开发与源码联调](../docs/development.md)

本机开发可使用 Compose 提供 PostgreSQL 和 Redis，集成测试另用[专用测试库](../backend/migrations/README.md#本地测试库)
