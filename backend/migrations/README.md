# 数据库迁移

迁移在构建时嵌入网关。单机启动和独立的 `migrate` 命令通过 SQLx 核对 PostgreSQL 中的 `_sqlx_migrations`，按编号执行待应用的 SQL。[多节点部署](../../deploy/cluster.md#升级与回滚)由部署方执行迁移。Gateway、Worker 和执行插件命令的多节点进程启动时只读校验迁移历史。缺失、失败、校验和不一致或超出兼容范围都会阻止启动

[冻结规则](#冻结规则) · [滚动迁移](#滚动迁移) · [排查迁移冲突](#排查迁移冲突) · [本地测试库](#本地测试库) · [状态所有权](../../docs/architecture.md#8-状态所有权) · [离线恢复](../../deploy/README.md#人工恢复数据库)

## 命名约定

- 表名使用小写 `snake_case`，实体集合使用复数，配置与单例状态使用自然语义，如 `runtime_settings`、`request_analytics_build_state`
- 业务归属使用领域前缀，同一实体统一使用 `client_api_key`、`account_group`、`provider` 等术语，不添加 `tbl_` 等对象类型前缀
- 统计时间粒度使用 `15m`、`1h`、`1d`；只保存计数的表保留 `_counts` 后缀
- 表名调整时同步查询、函数体及所属索引和约束名称，已冻结迁移仍保持原样

## 冻结规则

- 同一大版本内，合入 `main` 的 SQL 按字节冻结，包括注释和空白。变更 schema 或回填数据时追加编号迁移
- 从已发布的 alpha、beta、RC 升至后续允许的版本，须保留已发布 SQL 的编号和字节。同一轮 exp 也遵循追加规则。发布前用该发行线已发布版本的数据库验证升级，包括已发布的 RC
- 跨大版本须使用全新数据目录，可建立新的初始化基线。不同 exp 实验线之间以及从 exp 切换到普通发行线，须另行迁移需要保留的业务数据。可选通道见[版本命名与升级规则](../../deploy/README.md#版本命名与升级规则)

在迁移目录中将新 SQL 的 SHA-256 追加到 `.frozen-sha256`，与 SQL 一起提交。后端 CI 检查清单摘要和 SQL 登记情况。PR 对照目标分支基线，推送到已有的 `main` 时对照推送前的提交。基线清单中的每一行都须保留，无法取得基线时检查失败

```bash
cd backend/migrations
# 新增迁移时，将下列文件名替换为实际文件名
sha256sum 000N_xxx.sql >> .frozen-sha256
sha256sum --check --strict .frozen-sha256
```

## 滚动迁移

默认按停流升级编写迁移。确认当前和目标版本都能读写变更后的数据时，在本批每个新 SQL 文件的第一行声明同一个起点。例如当前库的最后一个迁移编号是 67，首行写 `-- cpr:rolling-from=67`。使用十进制迁移编号，不补前导零。声明随 SQL 冻结

按 Expand/Contract 方式拆分不兼容的改动

1. 先增加可共存的结构，核对默认值、约束和旧版写入。新旧字段并存时明确写入同步办法，分批回填并核对历史数据
2. 切换读写，确认旧实例和旧任务退出。结束回滚窗口后再用后续迁移删除旧结构。只有上一批程序已不依赖旧结构，清理迁移才可声明与它兼容
3. 在隔离库验证旧版持续读写、新版接入和旧版重启。声明由迁移作者负责，程序不会分析 SQL 的业务语义

[`migrate --check`](../../deploy/cluster.md#只读预检) 在同一只读快照中检查迁移历史和集群初始化状态。向前升级使用滚动迁移的校验规则，回滚使用常驻进程的启动规则。预检不持有迁移锁，不能替代执行时的校验

`migrate --rolling` 与普通迁移共用 SQLx 迁移锁。取得锁后核对已应用的完整前缀和本批全部声明。整批 SQL 和记录在一个事务内提交，禁止自行提交事务或使用非事务迁移。锁等待上限 5 秒，单条语句上限 30 秒。大表回填和需要事务外执行的操作另行安排

滚动迁移仅在新增记录的 `description` 末尾附上起点与批次摘要。旧构建逐项核对已知迁移，再用本构建的末尾编号、新增编号及其 SQLx 校验和重算摘要。所有额外记录必须属于同一批。普通迁移不生成该标记，重复执行滚动命令也不会补写已有记录

## 排查迁移冲突

先确认正在启动的程序版本、目标数据库和迁移来源，再在目标库只读查询已应用的迁移记录

```sql
SELECT version, description, success, encode(checksum, 'hex') AS sha384
FROM _sqlx_migrations
ORDER BY version;
```

- **编号缺失**时，检查构建该版本的迁移目录是否包含数据库已记录的编号
- **校验和不一致**时，将查询结果与该编号 SQL 文件的 SHA-384 比对。`.frozen-sha256` 中的 SHA-256 仅用于校验仓库文件

若数据库使用了另一套迁移基线，可从分歧前的备份[离线恢复](../../deploy/README.md#人工恢复数据库)，或在独立目标库迁移业务数据。保留原库及其校验记录，直接改写校验和会掩盖 schema 差异

## 本地测试库

为集成测试准备专用 PostgreSQL 与 Redis，启动方式见[开发指南](../../docs/development.md#启动宿主)。测试会创建随机 schema、Redis key 和临时认证用户，请使用独立于业务数据的实例

- PostgreSQL 测试用户需要创建、删除 schema 和角色的权限
- Redis 测试用户需要读写测试键、执行脚本及创建、删除 ACL 用户的权限
- 备份恢复测试需要在测试进程的 `PATH` 中提供与 PostgreSQL 服务端版本匹配的 `pg_dump` 和 `psql`

在运行测试的终端设置连接信息，两条 URL 都须包含符合 [Store 密码要求](../../deploy/README.md#设置密码)的密码。测试凭据可使用 `openssl rand -hex 24` 生成的十六进制值，避免 URL 转义

```bash
export CPR_TEST_DATABASE_URL='postgres://<user>:<password>@127.0.0.1:5432/<db>'
export CPR_TEST_REDIS_URL='redis://:<password>@127.0.0.1:6379'
unset CPR_DATABASE_URL CPR_REDIS_URL CPR_DATABASE_PASSWORD CPR_REDIS_PASSWORD
```

将占位值替换为测试服务的实际用户、密码和数据库名。测试 URL 携带密码；部署配置仍将 URL 与密码分开，清除上述部署环境变量可避免它们覆盖测试配置

插件 Runtime 默认复用这组服务。若设置了 `CPR_PLUGIN_TEST_DATABASE_URL`，还须设置对应的 `CPR_PLUGIN_TEST_REDIS_URL`，密码要求相同

### 确认测试覆盖

在同一终端运行[后端验证命令](../../docs/architecture.md#验证命令)，根据连接配置判断测试是否实际访问了服务

- 本地 Store 用例缺少所需 URL，或插件 Runtime 用例未配置任何数据库时，会提前返回。即使结果显示通过，也不能计入集成验证
- 插件测试缺少选定数据库对应的 Redis URL、已配置的服务连接失败或 CI 缺少测试服务时，用例会失败

Store 的 PostgreSQL 临时 schema 夹具执行完整迁移集，并为这些测试连接设置异步提交，验证现行读写、事务可见性与回滚。
验证数据库崩溃后的持久性须使用独立数据库与生产连接配置，不复用这类夹具
