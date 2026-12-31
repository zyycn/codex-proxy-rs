# 执行、恢复与验收

按[入口](../SKILL.md)核准授权，分阶段查阅

## 发行通道核对

| 通道 | 阶段 | 可选更新 |
| --- | --- | --- |
| Stable | 正式版 | 正式版 |
| RC | 发布候选 | Stable、RC |
| Beta | 功能测试 | Stable、RC、Beta |
| Alpha | 早期开发 | 全部常规版本 |
| Exp | 临时实验 | 同基线、同轮实验的后续编号 |

- 正式版无后缀。预发行限 `vX.Y.Z-<阶段>.N`，阶段小写，`N` 从 1 起。不同实验分支不得共用 `X.Y.Z-exp.N`
- 构建类型仅 exp 用 `experimental`，其余用 `release`。预发行标记 Pre-release。发布前记录 GitHub Latest 与镜像 `latest`，事后确认未变
- 更新限同大版本。默认按运行版本推导通道，当次选择不持久化。检查与执行同规，仅允许升版。实验版不得跨实验线或转入常规通道
- 验收更新器须查上一发行实际能力。仅当前构建支持更新且存在合规目标时允许 `hasUpdate=true`。禁选版本不得出现在更新标记、可用版本或说明中。单独报告检查失败

## 执行发版

1. 复核入口副作用、目标版本、待推提交与工作区。`release/notes.md` 保持未提交，可暂存。其他已跟踪改动须先独立提交。勿暂存或清理无关文件
2. 按[项目约定](../../../../CONTRIBUTING.md#项目约定)核准共同作者，每人一个 `--co-author "名称 <邮箱>"`，无人则省略。入口不预填署名，AI 参与须用实际助手已知署名
3. 仅预检用 `release/publish --check "$release_version"`。获准发布且 Codex 为唯一共同作者时执行

```bash
release/publish --co-author "Codex <noreply@openai.com>" "$release_version"
```

入口更新 `release/version.yaml` 顶层 `version`，按[接口弃用规则](../../../../backend/crates/gateway-plugin/sdk/docs/manifest.md#接口弃用)维护 `plugin-api-deprecations.json`，连同说明提交为 `chore: bump version to <version>`。勿预改版本或单独提交说明

入口创建 annotated tag，原子推送分支与 tag，从长期分支触发 `release.yml`。工作流读取 tag 内说明，常规版追加安装入口、文档及 GitHub 变更列表

## 更新已发布页面

按 tag 读取原页，仅修改获准的 `name` 或 `body`，保留自动附录。回读核对，保持 tag、提交、附件及预发行状态，不重跑发布入口

已发公告不自动同步。另获同步授权时按[核对投递](telegram.md#核对投递)原位编辑

## 恢复与验收

先查本地与远端分支头、版本提交、tag、工作流、Release 及镜像。任务超时、失败或 Release 尚为草稿，版本镜像仍可能已公开

### 续跑原任务

源码无须修改时沿用原提交及 tag，核对指向后按断点恢复

| 断点 | 处置 |
| --- | --- |
| 未推送 | 补齐缺项，原子推送分支与 tag |
| 未触发 | 按入口提示执行 dispatch |
| Release 未公开 | 跟踪原 run，重跑失败任务。产物保留 7 天，过期后从原 tag 重跑 |
| 正式版已公开，稳定入口提升中断 | 获准恢复后执行 `gh workflow run release.yml --ref main -f tag="v$release_version" -f recover_latest=true`。核对公开附件及版本、提交对应镜像摘要，补齐稳定入口并同步通道表。保留已指向更新版本的入口 |
| 仅通道表写入失败 | 确认工作流可写 `main`。获准恢复后执行 `gh workflow run release.yml --ref main -f tag="v$release_version" -f index_only=true`。各通道均可据此复核附件并合并通道表 |

### 修复源码后同版本重发

1. 限旧工作流已停止、Release 与版本镜像均未公开、待清理提交未进入其他已发布 tag 历史。状态不明先查。已有公开产物则保留原提交，修复另发新版
2. 从失败版本提交的父提交接续后续功能及修复。跳过已核实的失败提交，保留最终说明为未提交改动，版本与弃用清单交发行入口维护。对照差异查漏
3. 仅清理本次失败的 tag 和草稿。远端改写须核准授权，以先前记录的分支头及 tag 对象 SHA 为显式租约，原子更新分支并删除未发行 tag。租约失配即停，不合并旧线
4. 修复验证通过后执行 `release/publish --check <version>`，再按[执行发版](#执行发版)重发。上一发行至新 tag 间本版本仅有一个发行提交，须与工作流构建提交一致

### 验收

- **页面与产物**　核准版本、预发行标记、中文正文、安装入口和 `Full Changelog`。首次发布手写正文与 tag 一致，正式版从上一正式版比较。按平台清单及工作流核对归档、校验和与镜像
- **后端**　查 `backend-validation`。复用 CI 时核对摘要中的源码提交、成功 CI 链接，确认发行提交仅改版本与说明。否则查本次完整后端任务。`quality / backend` 跳过不算通过
- **通道**　回读 `main:release/version.yaml` 的 `published`。按[通道表](#发行通道核对)核对各通道候选，实验版仅推进 `exp["X.Y.Z"]`。仅当通道前移时产生 `chore(release): update release channels to <version>` 提交
- **稳定入口**　正式版发布或恢复后核对 GitHub Latest 的 tag 与镜像 `latest` 摘要。保留 v3.42.0 在线升级所用 `update-index` 页面及 v3.42.1 的 `version.yaml` 附件
- **[频道](telegram.md#核对投递)**　单独核验投递，附已确认的消息链接。未确认如实注明，不重跑发行流程

交付版本、tag 对应提交、Release 与工作流链接及实际结果。失败、构建中或缺失产物须明示。发布不含运行实例升级
