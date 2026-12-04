# 数据库迁移

服务监听请求前，sqlx 按编号执行本目录的 SQL，并将文件校验和写入 `_sqlx_migrations`。已应用文件的校验和不匹配时，服务拒绝启动

[状态所有权](../../docs/architecture.md#8-状态所有权) · [离线恢复](../../deploy/README.md#人工恢复数据库)

## 命名约定

- 表名使用小写 `snake_case`，实体集合使用复数，配置与单例状态使用自然语义，如 `runtime_settings`、`request_analytics_build_state`
- 业务归属使用领域前缀，同一实体统一使用 `client_api_key`、`account_group`、`provider` 等术语，不添加 `tbl_` 等对象类型前缀
- 统计时间粒度使用 `15m`、`1h`、`1d`；只保存计数的表保留 `_counts` 后缀
- 表名调整时同步查询、函数体及所属索引和约束名称，已冻结迁移仍保持原样

## 冻结规则

- 同一大版本内，合入 `main` 的迁移文件**按字节永久冻结**，包括注释和空白。修改 schema 或修正错误须追加编号迁移，使用 `alter` 或数据回填
- 跨大版本不支持在线升级，目标版本必须使用全新数据目录部署；此时可将已完成升级的 schema 折叠为新的初始化基线
- 支持连续升级的预发行线从首次发布起同样冻结迁移。alpha、beta、rc 到对应正式版必须保留
  已发布迁移的编号与字节；同一轮 exp 的后续发行也只能追加迁移。发布前以该发行线已发布版本
  的数据库验证升级路径，不能只与上一正式版比较。不同 exp 实验线之间、exp 与正式版之间
  不保证迁移历史兼容
- `.frozen-sha256` 使用 `sha256sum` 格式。新增迁移时在同一提交执行 `sha256sum 000N_xxx.sql >> .frozen-sha256` 入册；CI 校验文件字节、SQL 登记完整性及 PR 中清单只增不改

从迁移目录检查已登记文件：

```bash
cd backend/migrations
sha256sum --check --strict .frozen-sha256
```

校验和不一致时无法自动恢复。核对运行版本与文件来源，不要改写数据库中的校验和

## 本地测试库

为集成测试准备专用 PostgreSQL 与 Redis 实例，服务启动方式见[开发指南](../../docs/development.md#启动宿主)。测试会创建随机 schema、Redis key 和临时认证用户，不能连接生产实例

- PostgreSQL 测试用户需要创建、删除 schema 和角色的权限
- Redis 测试用户需要读写测试键、执行脚本及创建、删除 ACL 用户的权限
- 备份恢复测试需要在测试进程的 `PATH` 中提供与 PostgreSQL 服务端版本匹配的 `pg_dump` 和 `psql`

在运行测试的终端设置连接信息，两条 URL 都须包含符合 [Store 密码要求](../../deploy/README.md#手动安装)的密码。测试凭据可使用 `openssl rand -hex 24` 生成的十六进制值，避免 URL 转义

```bash
export CPR_TEST_DATABASE_URL='postgres://<user>:<password>@127.0.0.1:5432/<db>'
export CPR_TEST_REDIS_URL='redis://:<password>@127.0.0.1:6379'
unset CPR_DATABASE_URL CPR_REDIS_URL CPR_DATABASE_PASSWORD CPR_REDIS_PASSWORD
```

将占位值替换为测试服务的实际用户、密码和数据库名。测试 URL 携带密码；部署配置仍将 URL 与密码分开，清除上述部署环境变量可避免它们覆盖测试配置

插件 Runtime 的真实子进程与持久化测试默认复用这组服务。需要单独实例时，同时设置 `CPR_PLUGIN_TEST_DATABASE_URL` 与 `CPR_PLUGIN_TEST_REDIS_URL`，密码要求相同

按[后端验证命令](../../docs/architecture.md#验证命令)运行测试。Store 用例在所需 URL 缺失时本地提前返回；插件 Runtime 用例在两组数据库 URL 均未设置时本地提前返回，选定数据库后缺少对应 Redis URL 会失败。CI 要求配置测试服务

提前返回的用例可能仍显示通过，不能据此认定 PostgreSQL / Redis 行为已验证。URL 已设置但连接失败时，用例会失败，不按未配置处理

Store 的 PostgreSQL 临时 schema 夹具执行完整迁移集，并为这些测试连接设置异步提交，验证现行读写、事务可见性与回滚。
验证数据库崩溃后的持久性须使用独立数据库与生产连接配置，不复用这类夹具
