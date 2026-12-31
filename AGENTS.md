# 项目协作约定

结合上文确定对象，按动作逐项匹配，**执行全部命中技能**。定案前通读各 `SKILL.md`、适用流程及必读引用，指定章节只读该节。任务变化时补读

规范与其他操作分开读取。核对返回正文，失败或截断时单独补读缺项。仍有缺口时说明影响，仅暂缓相关判断或操作

| 任务 | 技能 |
| --- | --- |
| 评估、分析、排障、开发、优化、修复、重构、审查、验收，含只读判断、Issue 排查、文档与技能维护 | 先读 [cpr-dev-guide](.agents/skills/cpr-dev-guide/SKILL.md) |
| 审查 PR（含“看下这个 PR”“能合吗”）、创建 PR、向 PR 推送 | [cpr-dev-guide](.agents/skills/cpr-dev-guide/SKILL.md) + [cpr-github-pr](.agents/skills/cpr-github-pr/SKILL.md) |
| 草拟、更新 PR 或处理评论 | [cpr-github-pr](.agents/skills/cpr-github-pr/SKILL.md)，涉及技术判断或修改叠加开发指南 |
| 草拟、提交、补充或回复 Issue | [cpr-github-issue](.agents/skills/cpr-github-issue/SKILL.md) |
| 独立插件开发、排障、审查、验收，含宿主与插件归因 | [cpr-dev-guide](.agents/skills/cpr-dev-guide/SKILL.md) + [cpr-plugin-dev](.agents/skills/cpr-plugin-dev/SKILL.md)。仅改宿主用开发指南 |
| 仅构建、打包或分发独立插件 | [cpr-plugin-dev](.agents/skills/cpr-plugin-dev/SKILL.md) |
| 版本规划、发布说明、Telegram 公告、发行 tag、发布、失败恢复与产物验收 | [cpr-release](.agents/skills/cpr-release/SKILL.md) |

审查默认只读。修复、提交、推送、发布、合并分别按授权执行。普通提交不建 PR，排障不发帖，发版准备不写远端。勿读无关凭据，提交、截图及报告禁含密钥、代理认证、令牌或请求转储

## GitHub 协作

- **回复**　按原讨论选技能。修复 Issue、提 PR 并回复时，依次执行开发、PR、Issue 技能。先读原帖、相关评论与[回复口吻](CONTRIBUTING.md#github-回复口吻)。目标不明时先做明确部分，发送前确认
- **写入**　核准仓库、目标与授权。优先用连接器，`gh` 指定 `--repo`，多行正文用结构化字段或 UTF-8 文件配合 `--body-file`。结果不明先查远端，确认未生效再重试。成功后回读并附链接

## 任务延续与收尾

续接时保留目标、授权、阶段、已读规范与约束、代码状态、命令、结果及待办。复用有效证据，远端更新或冲突解决后按差异及依赖补验

交付前对照原诉求和各技能逐项复核产出与[验证结果](CONTRIBUTING.md#验证)，补齐遗漏，注明未验项

**分析、排障与审查**　结论逐项分列「场景诉求」（场景与预期）和「根因」（首次偏差及依据）。根因未明时区分事实、推测和验证缺口

<!-- CODEGRAPH_START -->
## CodeGraph

仅仓库根有 `.codegraph/` 时使用，不自行建索引。首次查询代码前在根目录执行 `codegraph sync`，拉取、切换分支或改代码后，在下次查询前重新同步。失败时报告并以当前源码核实

理解或定位代码先用 `codegraph_explore` 或 `codegraph explore "<问题或符号>"`，再按需搜索或读文件。查单个符号或整份文件可用 `codegraph_node` 或 `codegraph node <符号或文件>`。延迟加载的工具按名称查找
<!-- CODEGRAPH_END -->

## Code Review Rules

- 先读[开发指南](.agents/skills/cpr-dev-guide/SKILL.md)，审查 PR 加读 [cpr-github-pr](.agents/skills/cpr-github-pr/SKILL.md)。按[审查标准](CONTRIBUTING.md#审查标准)核对目标分支、实际差异、调用链与测试，追溯特殊分支原始场景
- 用中文说明[场景诉求与根因](#任务延续与收尾)，判断问题是否成立、方案是否合理及修复效果。聚焦本次引入或加重的问题。建议复用时指出已有实现
- 页面按[界面验证](CONTRIBUTING.md#界面验证)核对分工、截图和交互证据，列出缺项
- 说明范围，按实际影响定级，不因工具过滤抬级。未发现问题不代表维护者批准
