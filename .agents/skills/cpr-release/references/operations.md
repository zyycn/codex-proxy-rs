# 执行、恢复与验收

只在实际发布、更新已发布页面、恢复失败步骤或验收发行时读取对应章节，先核对[入口](../SKILL.md)中的范围与授权

## 发行通道核对

- alpha 是下一正式版本的早期开发阶段，beta 是功能测试阶段，rc 是发布候选，exp 是临时功能实验。
  预发行采用 `vX.Y.Z-<阶段>.N`，`N` 从 1 开始；正式版不带预发行后缀，不新增未约定的通道名称。
- 更新候选由本次检查或安装选择的通道决定：Stable 仅正式版，RC 包含正式版，Beta 包含 RC 与正式版，Alpha 包含所有常规阶段。
  仅接收同一大版本内严格更高的版本，可跟随后续小版本与补丁版本，默认按运行版本推导通道；临时选择不保存、不允许降级。
  exp 仅接收同基线、同一轮实验的后续编号，不能跨实验线或转入其他阶段；不同实验分支不得共用一个 `X.Y.Z-exp.N` 系列。
- 核对目标工作流的构建类型：正式版及 alpha、beta、rc 为 `release`，exp 为 `experimental`。
  所有预发行均标记为 Pre-release，不设置 GitHub Latest、不覆盖镜像 `latest`。
  发布预发行前记录这两个稳定入口，发布后回读确认未改变。
- 验收更新器时，核对检查更新与执行更新使用相同规则。只有当前构建支持更新且存在允许的更高目标时
  才能返回 `hasUpdate=true`；被禁止的目标即使版本领先，也不能出现在更新标记、可用版本或发布说明中。
  检查失败须单独报告。核对上一发行实际包含的更新能力，不能因新包支持在线更新就宣称旧包也能在线安装它。

## 执行发版

调用入口前重新核对当前脚本的副作用、目标版本和待推送提交，保留无关工作区内容，不自动清理或暂存用户文件。
先编辑 `release/notes.md`，保留为未提交改动（已暂存或未暂存均可）；其他已跟踪文件的改动应先单独提交。
脚本更新 `release/version.yaml` 的顶层 `version`，按[接口弃用规则](../../../../backend/crates/gateway-plugin/sdk/docs/manifest.md#接口弃用)校验并维护 `plugin-api-deprecations.json`，与手写发布说明一起提交为 `chore: bump version to <version>`。
不要提前单独提交说明或把版本文件改成目标版本；脚本要求说明相对 HEAD 有改动，并自行更新版本号。
按[项目约定](../../../../CONTRIBUTING.md#项目约定)核对实际共同作者。入口不预填署名，每位共同作者各传一次 `--co-author "名称 <邮箱>"`，没有共同作者时省略。AI 参与时使用实际助手已知的署名，不能猜测或漏填

准备完成且用户已授权发布后，使用已确定的版本和署名执行。以下示例适用于 Codex 是唯一共同作者的情况

```bash
release/publish --co-author "Codex <noreply@openai.com>" "$release_version"
```

该命令会创建上述版本提交与 annotated tag，原子推送分支和 tag，再从长期分支手动触发 `release.yml`。
只读预检使用 `release/publish --check "$release_version"`。发布工作流读取 tag 中的手写说明，为常规版本追加安装入口、文档和 GitHub 变更列表。

## 更新已发布页面

只调整已发布页面的标题或正文时，编辑对应 GitHub Release 的 `name` 或 `body` 并回读核对；
保持已有 tag、源码提交、附件和预发行状态，不重新执行发布入口。

## 恢复与验收

先核对本地与远端的分支头、版本提交、tag，以及对应的工作流、GitHub Release 和版本镜像。超时或任务失败不等于版本未公开；即使 Release 还是草稿，版本镜像也可能已经推送

### 续跑原任务

源码无需修改时保留版本提交和 tag，核对两者指向后从断点继续：

- 尚未推送：补齐缺失的步骤，按入口原子推送分支和 tag
- 已推送但未触发：使用入口提示的 dispatch 命令
- Release 尚未公开时，跟踪原 run 并重跑失败任务。构建产物保留 7 天，过期后从原 tag 重跑工作流
- 正式版已公开，GitHub Latest 或镜像 `latest` 提升中断时，在已有恢复授权下执行 `gh workflow run release.yml --ref main -f tag="v$release_version" -f recover_latest=true`。任务核对公开附件、版本镜像与 tag 提交对应的镜像摘要，补齐稳定入口后同步通道表。若任一稳定入口已经指向更新版本，则保留现有入口
- 仅通道表写入失败时，确认工作流能写入 `main`，按已有授权执行 `gh workflow run release.yml --ref main -f tag="v$release_version" -f index_only=true`。各通道均可用此入口重新核对公开附件并合并通道表

### 修复源码后同版本重发

1. 确认旧工作流已停止、该版本没有公开 Release 或版本镜像，且待清理提交不在其他已发布 tag 的历史中。已有公开产物时保留原提交和 tag，代码修复另发新版本；发布状态不明时先查清
2. 从失败版本提交的父提交重新接上后续功能和修复，跳过已核实的失败版本提交。保留最终说明为未提交改动，版本号和插件弃用清单交给发行入口。核对差异，确保修复未丢失、失败提交已不在待发历史中
3. 只清理本次失败的 tag 和草稿。涉及远端改写时，先核对授权，以事先记录的分支头和 tag 对象 SHA 作显式租约，原子更新分支并删除未发行 tag。租约不匹配就停止，不合并旧线
4. 修复验证通过后执行 `release/publish --check <version>`，再按[执行发版](#执行发版)重发。核对上一发行至新 tag 的历史中只有一个本版本的发行提交，且与工作流构建的提交一致

### 验收

- 发布完成后核对 GitHub Release 的版本、正式版/预发行状态和中文变更正文；对照平台清单与工作流确认归档、校验和及镜像产物。
  手写正文应与 tag 内的说明一致，核对安装入口和 `Full Changelog` 指向目标版本，正式版的比较范围从上一正式版开始
- 核对 `backend-validation` 的结果。复用时检查摘要中的源码提交和成功 CI 链接，确认发行提交仅修改版本与说明；未满足复用条件时检查本次完整后端任务，不能把 `quality / backend` 的跳过单独记为测试通过
- 回读 `main:release/version.yaml` 的 `published`。正式版参与同一大版本四个普通通道的比较；RC 参与 RC、Beta、Alpha，Beta 参与 Beta、Alpha，Alpha 只参与自身。实验版只推进 `exp["X.Y.Z"]`。有通道推进时应有 `chore(release): update release channels to <version>` 提交；重复执行或较旧版本未推进任何通道时无提交
- 正式版提升或恢复后，回读 GitHub Latest 的 tag 与镜像 `latest` 的摘要，核对两者均指向预期正式版
- 保留 v3.42.0 在线升级使用的 `update-index` 页面和 v3.42.1 的 `version.yaml` 附件
- 返回版本、tag 对应提交、Release/工作流链接及实际结果。失败、仍在构建或缺失产物时明确说明，不能称为发布成功；
  Release 和镜像已生成也不表示用户的运行实例已经升级。
