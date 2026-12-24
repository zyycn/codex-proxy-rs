<!-- prettier-ignore -->
<div align="center">

<img src="../frontend/public/favicon.svg" alt="Codex Proxy RS" width="72" height="72" />

# 管理端主题系统

浅色、深色、预置配色与自定义主题的配置和实现说明

[界面约定](#界面文案与信息层级) · [语言与字体](#语言与字体) · [Token 模型](#token-模型) · [运行时架构](#运行时架构) · [主题编辑器](#主题编辑器) · [样式与命名](#样式与命名约定) · [扩展指南](#扩展指南) · [验证](#验证)

</div>

在管理端「主题设置」选择预置配色，或调整颜色、字号、圆角和组件样式。设置仅保存在当前浏览器。
Vue 组件通过 CSS Variables 和 Tailwind CSS 4 使用主题，无需 Ant Design 组件库或 CSS-in-JS

## 设计原则

- **Seed 与 Map 可追踪**：主色和功能色均按 Ant Design 从 Seed 派生 P1-P10；浅色 P6 等于 Seed，深色 P6
  经过暗色色板适配。全局 `colorPrimary` 保留原始 Seed；功能色 Base 保留 P6。文字和按钮组件可在派生层做对比度校正，Seed 不随之改写
- **主色与表面**：品牌色负责交互和强调，柔光可从主色提取环境色。手动背景和组件覆盖优先，文字由文本 Seed 派生
- **语义独立**：成功、警告、错误、信息和链接色各自派生，不随品牌色改变
- **无边设计**：依靠表面色差、间距和光影表达层级，不使用装饰边框、竖向分隔线或竖条选中标记。保留键盘焦点与错误提示
- **运行时可定制**：浏览器按用户设置实时生成 CSS Variables
- **单一事实源**：Store 只保存最小配置，所有 Map、Alias 与未覆盖的 Component Token 均由纯函数生成
- **行为透明**：任意自定义 Seed 都进入统一算法，页面只选择角色。功能色 `text` 与 `on-container` 分别依据中性
  Surface 和自身 Container 三态做对比度保护，不使用固定色相的文字锚点覆盖自定义 Seed；交互仍尊重
  `prefers-reduced-motion`

## 界面文案与信息层级

- **沿用已有设计**：参考原页面和同类实现，复用布局、控件、操作位置与状态展示。只有现有结构无法承载需求时才调整，并说明具体问题
- **按作用范围摆放操作**，例如单行操作沿用表格已有的行操作区，整表操作沿用列表工具栏。同层内容沿用相邻区域的对齐边线，同组控件保持一致的间距，换行后仍能看出标签、控件与操作的对应关系
- **页面文案言简意赅**，控件含义清楚就省去说明。必要的限制、失败原因和操作后果就近简述，用法和示例放在文档中
- **界面文案结尾不加句号**。标题、标签、按钮、帮助、空状态、提示和错误文案使用短语或短句，省去分号。必要时可在文案中间用句号分隔完整句子，多个要点可拆成字段、短行或列表。URL、版本号、小数、代码、原始日志和用户输入保留原样
- **按内容选择提示方式**：Tooltip 用于短名称或单句补充，Popover 用于需要阅读、多段说明或含链接的内容，复用项目现有组件
  帮助入口需可识别、可通过键盘和触屏打开，图标提供可访问名称，不依赖悬停才能读到必要内容
- **避免大字报**：不堆叠超大标题、口号、整屏介绍、重复副标题或大段说明卡片，页面尽快进入数据、筛选和操作
  页面标题与关键指标沿用已有组件的强调方式，辅助说明使用正文或次级文字层级，不通过放大字号、加粗整段或增加大块留白来突出普通说明
- **按任务组织空间**：优先使用紧凑的工具栏、表格、表单和必要的指标卡，卡片承担独立的信息或操作职责，不为每段说明单独套卡
  密度以可读、可点击为边界，保留窄屏换行和必要的控件间距

| 场景 | 参考入口 | 关注点 |
| --- | --- | --- |
| 页面头部 | `@codex-proxy/ui` 的 `ZPageHeader`、[系统概览](../frontend/src/views/dashboard/components/DashboardOverview.vue) | 简短标题、必要的统计范围或状态、就近操作 |
| 内容与指标 | `@codex-proxy/ui` 的 `ZCard`、[指标卡](../frontend/src/components/SummaryCard.vue)、[指标网格](../frontend/src/styles/index.css) | 概览、账号管理和分析统计共用 `metric-grid`，按 `@container/page` 的可用宽度切换一列、两列或四列 |
| 表单帮助 | [API Key 账号字段](../frontend/src/providers/openai/accounts/ApiKeyFields.vue) | 直接命名字段，在对应位置提供短提示和示例 |
| 详细规则 | [自动审批并发帮助](../frontend/src/views/settings/components/GuardianReviewCard.vue) | 标签旁帮助图标打开 Popover，页面保留短提示，浮层补充规则和示例 |
| 账号与用量展示 | [账号额度窗口](../frontend/src/components/account-usage-window/index.vue)、[共用用量表格](../frontend/src/components/usage-records-table/index.vue) | 复用后端展示字段和共享 presenter，管理端与 Key 页保持同一展示口径 |

页面查询、表单状态与纯展示逻辑的归属见 [前端模块职责](architecture.md#34-前端模块职责)

## 语言与字体

应用使用 Vue I18n Composition API，语言标识为 `en`、`ja`、`zh-Hans`、`zh-Hant`。资源按领域存放在 `frontend/src/i18n/locales/`，使用 `领域.功能.用途` 的语义 key，例如 `accounts.connectionTest.description`，各语言保持相同 key 和具名参数

优先使用浏览器本地保存的有效语言，其他情况使用简体中文

业务语言包及对应 UI 文案按语言加载，首次只加载当前语言，加载成功后缓存资源。缺失消息显示为空，不回退到其他语言或显示 key；切换时语言包加载失败则保留当前语言

- 标签、帮助、ARIA、通知和图表显式取消息；列定义、选项和展示投影使用响应式计算，不把翻译结果存进业务数据
- 完整句子使用具名参数，含组件的消息使用 `I18nT`；数量使用 Vue I18n 复数规则，不拆词拼接
- 专业缩写在各语言中保留原样及规范大小写，例如 `TTFT`、`RPM`、`TPM`、`API`、`HTTP`、`WS`、`RC`，直接显示时不翻译或展开，必要的全称和解释放入帮助提示
- 英文使用句首大写和美式拼写，统一 Account、Proxy、Usage、Rate limit、API key、TTFT 等术语，协议标识和用户值保留原样
- 英文按钮和标签用短语，省去上下文已说明的对象，保留统计口径、单位和操作后果。切到英文检查窄屏与侧栏展开时的布局，确保关键数值和操作名称完整可读
- 日语使用简短自然的界面用语，按钮使用「保存」「キャンセル」等短语，提示使用敬体。检查窄屏下的按钮、开关和表格列宽
- 繁体中文只转换简体原文的字形，保持措辞与语序，不替换地区用词，例如 `数据 → 數據`、`设置 → 設置`
- 只翻译应用拥有的文本，具体后端错误、上游诊断、日志和独立插件内容保留原文；固定错误码在请求层映射，业务分类码优先保留后端公开的具体原因，无原因时使用本地兜底文案
- 侧边栏语言图标展开就地选项，选择后切换并收起；品牌区固定显示 `Codex Proxy`、`Rust build` 和版本号
- UI 库默认文案由 `ZConfigProvider` 提供，命令式通知通过 `plugins/notification.ts` 绑定同一个语言来源，组件约定见 [UI 国际化](https://github.com/zyycn/codex-proxy-ui/blob/main/playground/guide/i18n.md)

正文默认使用 Inter Variable，中文及缺失字形按系统无衬线字体栈回退。代码使用 JetBrains Mono Variable，中文由系统字体补齐，不随语言切换额外修改字重。默认值由 UI 库持有，应用负责加载字体包，图表读取同一字体 Token

## 架构概览

```mermaid
flowchart LR
  A[Pinia 持久化配置] --> B[createTheme]
  B --> C[Seed Token]
  C --> D[Map Token]
  D --> E[Alias Token]
  E --> F[Component Token]
  F --> G[#z-runtime-theme]
  G --> H[Vue / Tailwind / ECharts]

  B --> I[Theme Editor 草稿]
  I --> J[Shadow DOM 预览]
  J --> K[首页画板 / 组件概览]
```

| 层 | 入口 | 职责 |
| --- | --- | --- |
| 基础组件 | `@codex-proxy/ui` | 稳定组件与通用函数，不承载业务状态 |
| 主题算法 | `@codex-proxy/ui/theme` | 规范化配置，派生 Seed → Map → Alias → Component，生成并提交 CSS Variables |
| 样式 | `@codex-proxy/ui/styles.css` | 基线、组件样式与完整工具类样式 |
| Tailwind 合同 | `@codex-proxy/ui/tailwind.css` | 公开 Token 名称，供应用自己的 Tailwind 构建使用 |
| 状态 | [`stores/modules/theme.ts`](../frontend/src/stores/modules/theme.ts) | 持久化配置、系统明暗偏好、切换动作与动画 |
| 主题编辑器 | `@codex-proxy/ui/theme-editor` | 编辑面板、修改计数、草稿恢复、预览画板与缩放 |
| 宿主接入 | [`AppearanceSettingsSection.vue`](../frontend/src/views/theme/components/AppearanceSettingsSection.vue) | 读取已保存配置、挂载管理端预览、保存并应用 |

`codex-proxy-ui` 的组件与主题不依赖宿主 Store、路由或 API。应用通过上述公开入口消费；插件页面把 UI、Vue 和 Tailwind CSS 4 样式编译进包内静态资源，不借用宿主运行时模块。
插件页面的标题与副标题由宿主呈现，内容区只渲染业务；主题变化通过宿主桥同步，接入方式见
[SDK 页面与宿主桥](../backend/crates/gateway-plugin/sdk/docs/capabilities.md#页面宿主桥-v2)。
`theme/` 根目录只保留公开入口 `index.ts` 和唯一类型文件 `types.ts`；内部实现按 `core/`、`derive/`、`runtime/` 分层，不增加嵌套 barrel。
纯派生模块不访问 DOM，`theme/runtime/browser.ts` 不包含派生规则，Theme Store 不复制算法。
普通 Map 字段按 camelCase → kebab-case 统一生成 `--z-*`；Semantic 与 Preset Color 仅维护各自的短角色表。
`ThemeTokenName` 在 `types.ts` 中由 Map 契约推导，无需手写重复的联合类型和对象映射

下文未带宿主路径的 `theme/`、`styles/` 均指 `codex-proxy-ui/src/` 下的目录，联调入口见[开发文档](development.md#源码联调)

## Token 模型

主题采用四层模型：

```text
Seed Token → Map Token → Alias Token → Component Token
```

### Seed Token

Seed 是用户配置与持久化的最小事实：

```ts
type ThemeMode = 'system' | 'light' | 'dark'
type ThemePresetId = 'default' | 'soft'
type ThemeColorId = 'relay-blue' | 'deep-teal' | 'signal-violet' | 'graphite' | 'custom'

interface ThemeCustomization {
  seed?: ThemeSeedOverrides
  component?: ThemeComponentOverrides
  tokenOverrides?: Partial<ThemeTokens>
}
```

| 类别 | Seed |
| --- | --- |
| 品牌 | `colorPrimary`，由预置 ID 或自定义 HEX 提供 |
| 功能色 | `colorSuccess`、`colorWarning`、`colorError`、`colorInfo`、`colorLink` |
| 中性色 | `colorTextBase`、`colorBgBase` |
| 尺寸 | `fontSize`、`sizeUnit`、`sizeStep`、`controlHeight` |
| 风格 | `borderRadius`、`shadowStrength` |

`customization.component` 单独配置表格行高 `tableRowHeight`，以及卡片、弹窗、通知、侧栏的圆角
`cardBorderRadius`、`modalBorderRadius`、`notificationBorderRadius`、`layoutSiderBorderRadius`

主题预设与[表面材质](#表面材质)独立选择，保存后一起应用到管理端

- 切换主题预设时更新品牌色和预设尺寸，保留材质、明暗模式、功能色、中性色和组件样式覆盖。尺寸和阴影强度仍等于原预设时随新预设变化，其他值保留
- 切换材质仅更新 `themePreset`，保留主题的选中标记和自定义设置

持久化键为 `codex-proxy-rs-theme`，`themePreset` 缺省为 `default`。Store 不保存完整色板或 CSS Variables，损坏的模式、预设、颜色与自定义值会在
初始化时规范化并回退到默认配置

### Map Token

#### 品牌与功能色

品牌色和功能色使用 `@ant-design/colors` 从一个 Seed 生成十阶色板。本文 P1-P10 指生成器返回数组的第 1-10 项，
不是 Ant Design 组件库再次重映射后的角色编号。项目的映射集中在 `theme/derive/roles.ts`：

| 角色 | 浅色 | 深色 |
| --- | --- | --- |
| 全局 Primary Base | Seed | Seed |
| 功能色 Base | P6 | P6 |
| Primary / 功能色 Hover、Active | P5、P7 | P8、P6 |
| Primary Text Hover、Text、Text Active | P5、P6、P7 | P8、P7、P6 |
| Primary On Container | P6 | P7 |
| 功能色 Text Hover、Text、Text Active | P5、P7、P7 | P8、P7、P10 |
| 功能色 On Container | P6 | P9 |

弱语义 Container 由中性 Container 与对应 Base/Hover/Active 按 recipe 权重混合；描边同样混色，再相对中性
Container 保证 3:1。功能色 Hover/Active 相对中性 Container 保证 3:1，Base 不做该校正。`text` 依据页面、
容器、浮层和交互填充等中性 Surface 校正；`on-container` 单独依据语义 Container 的默认、Hover、Active 三态
校正到至少 4.5:1，避免为了彩色底对比度而削弱中性表面上的颜色辨识度。
对比度校正由 UI 库的主题算法统一执行；互相矛盾的自定义前景/背景组合不保证全部达标

#### 分类与图表色

分类、图表与数据强调使用 Ant Design Preset Color 的角色结构。Blue、Green、Orange、Red 分别复用
`colorInfo`、`colorSuccess`、`colorWarning`、`colorError`，保证通用彩色与可编辑语义 Seed 同源；没有语义对应的
Cyan、Purple 从 `@ant-design/colors` 的 `presetPrimaryColors` 取得 Seed。
Preset 的实心色使用 P6，普通 Container、Strong Container 与边界按 recipe 权重混合；浅色文字取 P7，深色取 P8
并保留 HSL 最低明度 0.7。`text` 相对中性 Container 校正，`on-container` 同时相对普通和 Strong Container
校正到 4.5:1；彩色容器里的文字与图标应使用 `on-container`，普通数值与标签不直接使用 `solid`

#### 中性表面与文字

背景与文本 Seed 进入独立的 Surface Map，生成：

- `colorBgLayout / Container / Elevated / Spotlight / Mask`
- `colorFillSecondary / Tertiary / Quaternary`
- `colorText / Heading / Secondary / Tertiary / Quaternary / Disabled`
- `colorBorder / BorderSecondary / Split / Shadow`

编辑器中的背景和文字基色只随明暗模式或手动设置改变。手动设置 `colorBgBase` 后，两个模式均以该值为底色，直至单项恢复

未指定基础背景时，优先使用当前预设的明暗底色。没有预设底色时，默认材质使用模式底色，柔光根据主色的色相和色度轻调环境底色。主色接近星津夜航时平滑过渡到蓝白基准。环境色只参与表面派生，不写回 Seed

默认浅色采用中性锚点，默认深色使用 HSL 色调派生；自定义中性色按外观距离平滑过渡到背景和文字 Seed 的 RGB 混色结果。
Input、阴影与其他 Component Token 从 Fill、Surface、Primary 和 Semantic 派生，不在常量文件维护整套颜色表

Surface 中的三级 Fill 表示不透明的背景层级，Control Fill 与实际宿主叠加，分别描述控件默认、Hover、Active 与内部条目的底色。内部条目使用文本 Seed 的 6% 透明填充，明暗主题共用规则，组件通过对应 Token 消费

正常文字同时检查 Layout、Container、Elevated、文字交互背景、三级 Fill，以及控件透明填充和内部条目在各宿主上的合成色。
浅色额外检查选中和选中悬停背景，深色柔光也检查选项卡片的选中背景。正文、标题和 Secondary 至少 7:1，
Tertiary 至少 5.5:1，Quaternary 至少 4.5:1。
Disabled 使用独立的弱化颜色，不承担正常信息。控件填充由文字 Seed 和透明度派生，placeholder 使用 Quaternary。主按钮白字与功能色文字遵循各自的容器配对规则

### Alias Token

Alias 按视觉角色命名，使用 `--z-` 命名空间；整体分层对齐 Ant Design，并以 Container / On Container 表达成对的
语义表面与前景：

| 角色 | CSS Token | 主要消费者 |
| --- | --- | --- |
| 品牌交互 | `--z-color-primary*` | 主操作、选中态、焦点与强调 |
| 链接 | `--z-color-link*` | 普通文本链接 |
| 表面 | `--z-color-bg-*` | 页面、容器、浮层和遮罩 |
| 填充 | `--z-color-fill-*` | 轨道、弱背景和静态层级 |
| 文字 | `--z-color-text*` | 标题、正文和辅助信息 |
| 选择 | `--z-control-item-bg-active*` | Segmented、Select 和选择控件 |
| 焦点 | `--z-control-outline` | 键盘焦点和输入反馈 |
| 功能色 | `--z-color-info / success / warning / error-*` | 系统反馈与状态 |
| 预设彩色 | `--z-color-{blue,cyan,green,orange,purple,red}-{container,container-strong,border,solid,text,on-container}` | 分类标签与数据强调 |

Alias 不在页面中追加修色；中性与彩色文字在派生层执行各自的背景配对约束。Component
Token 直接覆盖时不会自动重算同组件的其他状态；需要保持梯度关系时应修改 Seed，而不是逐个覆盖 Map Token

### Component Token

当组件需要独立演进时，使用 `component[-part][-variant][-state]-property` 命名，不创造含义重复的全局别名

| 组件 | 代表 Token |
| --- | --- |
| Button | `--z-button-primary-color / bg / hover-bg / active-bg`、`--z-button-secondary-bg / hover-bg / active-bg`、`--z-button-shadow / active-shadow` |
| IconButton | `--z-icon-button-secondary-bg / hover-bg / active-bg` |
| Input | `--z-input-bg / hover-bg / active-bg / error-active-bg` 与对应 Shadow，`--z-input-tag-bg` 供 Select、InputTag 和折叠标签使用 |
| Switch | `--z-switch-unchecked-bg`、`--z-switch-unchecked-color` |
| Segmented | `--z-segmented-track-bg`、`--z-segmented-selected-bg / shadow` |
| 选项卡片 | `--z-option-card-bg / hover-bg / selected-bg` |
| Menu | `--z-menu-item-hover-bg`、`--z-menu-item-selected-bg / bg-image / shadow` |
| Dialog | `--z-modal-bg / border-radius / shadow / mask-filter` |
| Notification | `--z-notification-border-radius` |
| Popover | `--z-popover-header-bg`、`--z-popover-shadow` |
| Table | `--z-table-row-bg / stripe-bg / hover-bg / selected-bg / selected-hover-bg / height` |
| Pagination | `--z-pagination-active-bg / color` |
| Card | `--z-card-bg / bg-image / border-radius / shadow` |
| Layout | `--z-layout-sider-bg / bg-image / border-radius / shadow / mask-bg / mask-filter` |
| Scrollbar | `--z-scrollbar-thumb-bg / hover-bg` |
| BrandMark | `--z-brand-mark-bg`、`--z-brand-mark-color` |

管理端的 `AppSidebar` 用 `ZAside` 组合品牌、可滚动的 `ZMenu` 和底部操作区。菜单负责选中与子菜单展开状态，应用在 `select` 中执行路由或插件导航。移动端遮罩与模态焦点由宿主布局持有

组件状态由 UI 库的 Component 派生层统一生成，页面不维护混色系数：

| 角色 | 状态与可读性约束 |
| --- | --- |
| 主按钮 | 白字背景至少达到 4.5:1；Hover / Active 加深，不反向改写 Primary Seed |
| 输入控件 | Input、Select、Textarea、InputNumber 共用 Token；常态无边，Hover 与 Focus 保持相同背景和外圈 |
| 选项卡片 | 悬停底色接近选中色，移开即恢复。两种状态的强调文字均用 `primary-on-container`。选中项保留标记和投影，键盘聚焦显示焦点圈 |
| 次级操作 | 普通按钮与图标按钮各用自己的 Secondary Token；透明填充与宿主表面合成，`text` 与 `link` 无常态底色 |
| 侧栏导航 | 默认浅色下悬停与选中底色逐级加深，独立于表头。选中时加重图标和文字，折叠后保留图标的粗细差异 |
| 表格 | 表头、斑马纹、Hover 独立派生；固定列使用不透明合成背景，选中行保留 Primary 语义 |
| 错误与焦点 | Hover / Focus 不覆盖错误反馈；焦点外圈不受装饰性阴影强度影响 |
| 浮层头部 | 浅色取 Secondary Fill，深色取 Tertiary Fill；箭头与头部使用同一 Token，不借用表格背景 |

明暗模式分别派生，但共用组件合同。表格背景过渡覆盖普通行、选中行和固定列。组件遵循 [UI 库的过渡约定](https://github.com/zyycn/codex-proxy-ui/blob/main/playground/guide/installation.md#公共过渡动画)，尊重系统的减少动态效果偏好

可编辑字段与覆盖限制见[主题编辑器](#编辑能力)

[`AppBrandMark.vue`](../frontend/src/components/AppBrandMark.vue) 的底色在浅色模式默认取 `colorBgSpotlight`，深色模式默认取 `colorBgElevated`。自定义底色时，图形颜色自动校正对比度。浏览器通过 `/favicon.svg` 引用 `frontend/public/favicon.svg` 提供的固定黑白图标

### 通用颜色消费

主题层禁止声明账号套餐、推理类型或具体页面名称。业务组件只能选择通用 Preset Color 角色，例如 Cyan Container、
Purple Strong Container 或 Purple Solid；同一组颜色仍由运行时色板统一派生。`styles/tokens.css` 只保留白色、透明色与
作用域 `color-scheme`，不保存可换肤值或业务标识色。账户活动热力图以 Success Container 为起点、Success Solid
为终点生成中间密度；浅色与暗色使用同一规则。
图表数据系列也只引用通用 Preset Color Token

## 预置主题

### 表面材质

| ID | 名称 | 推荐品牌色 | 表面 |
| --- | --- | --- | --- |
| `default` | 默认 | 星津夜航 | 简洁表面与轻量阴影 |
| `soft` | 柔光 | 星津夜航 | 平整卡面、圆润下沿、短接触影与向下散开的柔影 |

柔光的卡面高光随卡片底色派生。侧栏使用容器底色和柔影，圆角只应用于靠内容一侧。选中导航在浅色模式使用偏白的填充，深色模式使用主色容器底。调节阴影强度时选中底色保持不变

选中导航、实心按钮与分段选中块默认使用较短的柔影，投影支持分别覆盖。按下实心按钮时缩短投影。输入区以浅填充区分，表格保留不透明行底

下拉与气泡使用中等投影，弹窗使用更宽的投影。弹窗底色介于容器与浮层之间，保留内部选项的层次。弹窗和移动端侧栏共用柔光遮罩，背景轻微虚化。开启系统减少透明度偏好时关闭虚化

装饰阴影关闭时仍保留悬停、选中、焦点和错误反馈

### 主题预设

| 配色 ID | 名称 | 主色 | 预设尺寸示例 |
| --- | --- | --- | --- |
| `relay-blue` | 星津夜航 | `#5983F4` | 18px 卡片圆角与 60px 表格行高 |
| `deep-teal` | 水墨江汀 | `#50605E` | 6px 卡片圆角与 60px 表格行高 |
| `signal-violet` | 粉墙回廊 | `#D395A8` | 8px 卡片圆角与 68px 表格行高 |
| `graphite` | 朱阙金瓦 | `#A34537` | 12px 卡片圆角与 54px 表格行高 |

单独编辑品牌主色不改变尺寸和风格。预置与自定义主题使用相同的 Surface、Map、Alias 与 Component 派生链路

## 运行时架构

### 启动顺序

[`main.ts`](../frontend/src/main.ts) 在 Vue 挂载前初始化主题：

```text
createApp
  → app.use(pinia)
  → persistedstate 同步水合 Theme Store
  → themeStore.initializeTheme()
  → app.use(router / auth)
  → app.mount('#app')
```

Theme Store 统一读取持久化配置并初始化主题，首个 Vue 组件渲染时即可使用主题变量

### CSS Variables 提交

主题内部和持久化配置使用 `color-primary`、`input-bg` 等语义 Token 名，不包含 CSS 前缀。
UI 构建插件 `CodexProxyUI({ themePrefix: 'z' })` 同时配置变量生成与样式引用，默认前缀为 `z`；
它与组件导出名、DOM 类名和 utility 类名独立，修改后需重新构建。配置方式见 UI 的[主题定制](https://github.com/zyycn/codex-proxy-ui/blob/main/playground/guide/theme.md#自定义主题前缀)

全局主题由 `<head>` 中唯一的运行时样式节点承载：

```html
<style id="z-runtime-theme">
:root[data-theme='dark'][data-theme-color='relay-blue'] {
  color-scheme: dark;
  --z-color-bg-layout: #0B111C;
  /* 其余 Map、Alias 与 Component Token */
}
</style>
```

根元素只保留 `data-theme` 与 `data-theme-color` 状态，Token 统一写入运行时样式表。
全局弹窗通过 Teleport 挂到 `body` 后仍继承根变量

> [!NOTE]
> Theme Editor 预览是例外：草稿 Token 经 `createThemeVars()` 转换后以内联变量写在影子环境的局部根节点上，仅影响预览，不污染已保存主题

### 切换与图表

- 用户主动切换时，以点击位置为圆心运行 View Transition；不支持时使用 180ms 颜色过渡
- 初始化、系统主题变化或减少动态效果时直接提交，不播放扩散动画
- 每次有效提交只增加一次 `themeRevision`，相同签名不会重复刷新
- `useThemeColor()` 接收语义 Token 名，通过 `getThemeVarName()` 读取当前前缀下的 CSS Variables；影子预览优先读取注入的局部变量
- 插件桥接传递语义 Token，由插件构建元数据指定的前缀生成 CSS 变量，宿主与插件可独立配置
- 图表 Option 在主题 revision 或预览 Token 改变后重算，`BaseChart` 通过 `setOption` 更新现有 Canvas

### 节日氛围

节日特效按日期自动启用

- 春节按北京时间（UTC+8）从除夕零点开启，到正月初八零点结束。自动判断使用[香港天文台历表](https://www.hko.gov.hk/tc/gts/time/conversion1_text.htm)中 2001 至 2100 年的正月初一日期
- 圣诞节按设备本地时间从 12 月 20 日至 26 日启用

登录页和管理端显示节日品牌图标，管理端和主题预览显示飘落粒子。系统开启减少动态效果时仅显示静态图标

## 主题编辑器

管理端 `/theme` 与组件库 Playground 共用 `ZThemeEditor`。组件用 `v-model` 更新草稿，按 `baseline` 计算修改数并支持整份撤销。
管理端通过插槽接入保存操作、节日效果和仪表盘。Playground 在同一画板内展示示例应用和组件，导出当前草稿对应的 TypeScript 代码。

编辑区宽度达到 760px 时，左侧 370px 面板独立滚动，右侧画板支持拖拽和缩放。管理端桌面高度固定为
`100dvh - 3rem`，切换编辑层级或预览类型时不改变外框高度。窄屏头部操作允许自然换行；手机端通过预览与编辑按钮
切换 Token 面板和实时画板，复用相同草稿、预览类型及缩放状态

### 编辑能力

| 区域 | 能力 |
| --- | --- |
| 全局 / 预设 | 模式、主题预设、表面材质 |
| 全局 / 颜色 | 自定义主色、功能色、链接、基础文本与背景、派生变量查看 |
| 全局 / 尺寸 | 字号、基础间距、尺寸步长、控件高度 |
| 全局 / 风格 | 通用圆角、阴影强度 |
| 组件 | Action、Form、Surface、Data Display、Navigation、Layout |
| 工作流 | 搜索、单项恢复、撤销草稿、恢复默认、保存并应用 |

Component Token 只开放对应组件实际消费的白名单字段，不允许在组件目录覆盖全局 Alias。未覆盖项使用全局 Seed 与
Alias 算法，避免主题配置逐渐退化成一份无法维护的完整 CSS 快照。

- 相同的默认值可以共享派生规则。输入背景覆盖只影响输入类控件，分段轨道单独设置。主按钮配色独立于当前页码和单选、复选标记
- 输入框、次级按钮、次级图标按钮的常态、悬停、激活底色，以及输入标签、分段轨道、菜单悬停底色均支持透明度。Seed、容器和表格背景只接受实色
- 开关关闭底色与品牌图标底色独立调整，对应文字和图形按实际底色校正对比度。错误输入框的激活底色和阴影独立于普通输入框
- 透明填充先合成再参与默认文字对比度计算，显式覆盖组件颜色时需检查各状态的可读性

### 草稿与保存

编辑器维护 `saved` 与 `draft` 两份状态：

1. 输入只更新草稿和局部预览
2. 修改计数按模式、材质、主题色、Seed、组件值和 Token override 分项统计
3. “撤销草稿”恢复到最近一次已保存配置
4. 单项恢复采用当前预设的尺寸和当前全局设置派生的组件样式。手动改回相同值时同步清除该项的自定义覆盖
5. “保存并应用”由 Theme Store 校验并规范化草稿，成功后更新保存基线

Store 在其他入口发生变化时更新保存基线；没有未保存修改才同步替换当前草稿，避免覆盖正在编辑的内容

### 隔离预览

`ZThemeEditor` 在预览区创建开放 Shadow Root，复制应用
样式，并把预览内容 Teleport 到影子根中。预览读取草稿模式，选择跟随系统时直接响应系统外观变化。
画布和操作控件先显示，选中的预览内容异步加载，就绪前画布留空，资源加载完成后同步影子根样式

- **首页画板**通过 `views/dashboard/components/DashboardOverview.vue` 展示固定样本，请求和刷新由真实概览页管理
- **组件概览**直接使用卡片、表单、提示、进度条、表格和菜单等组件，预览对应的背景、圆角和阴影
- 管理端画板为 `1600 × 1808`，Playground 画板为 `1440 × 910`，使用 CSS `zoom` 重排，不使用 `transform: scale()` 长期缩放文字
- 拖动画板任意位置都可平移，预览内容不接收点击或键盘焦点。滚轮以指针为锚点缩放，并提供缩小、100%、放大和适应画板操作
- 编辑面板和组件概览统一使用 `ZScrollbar`，滚动条空闲时自动隐藏

## 样式与命名约定

### CSS Token

- 全局 Token：`--z-color-bg-container`、`--z-font-size`
- Component Token：`--z-table-row-hover-bg`、`--z-input-active-shadow`
- Preset Color Token：`--z-color-purple-container-strong`、`--z-color-cyan-on-container`
- 业务组件按[通用颜色消费](#通用颜色消费)选择角色，不在主题层声明业务域名称
- Map 与 Component 字段由 `theme/core/tokens.ts` 统一生成语义 Token，运行时通过 `createThemeVars()` 输出 CSS 变量；禁止在解析器中再写平行的逐项映射表
- 不使用 `accent`、`soft`、`current`、`subtle` 等与现有角色重叠的平行词汇

### Vue 与 Tailwind CSS 4

组件优先使用 `bg-z-*`、`text-z-*`、`shadow-z-*`、`rounded-z-*` 等由 `@theme inline` 暴露的 utility：

```vue
<section class="rounded-z-card bg-z-bg-container text-z-text shadow-z-card">
  ...
</section>
```

仅当值需要在 CSS 函数、SVG 或局部派生中参与计算时，CSS 中直接读取 `var(--z-*)`，JavaScript 中通过 `getThemeVarName()` 生成变量名。不在页面组件中重新实现色阶、
对比度或明暗算法

共享包的 `styles/tailwind.css` 是唯一 `@theme inline` 注册表，只注册 Tailwind 名称，不保存主题值。注册表按基础、排版、颜色、圆角、阴影、间距与尺寸排序；
颜色再按基元、表面、主色与链接、语义、预设、数据、组件分组。
Preset 家族按字母排序，每个家族固定使用 `container → container-strong → border → solid → text → on-container`。主题值由
`initializeTheme()` 在 Vue 挂载前动态生成并提交，不维护构建期快照

全局元素基线统一放进共享包 `styles/base.css` 的 `@layer base`，确保组件 utility 可以按 Tailwind 层级正常覆盖；可复用的
原生滚动条声明使用 Tailwind CSS 4 `@utility`。组件内能等价表达的简单 SVG、渐变、原生外观与伪元素优先使用
utility / arbitrary variant；Vue Transition、跨浏览器 Range、动态富文本 `:deep()`、复杂纹理与关键帧继续保留局部
`<style scoped>`，不为追求原子化牺牲可读性

### 视觉状态

- 静态填充、Hover、Active 与 Selected 必须使用不同角色，不能复用一个变量制造所有层级
- 输入控件常态无边；明暗模式的 Hover 与 Focus 均保留同色、同宽外圈反馈。Hover 仅在未聚焦时生效，错误与禁用状态优先
- 表格斑马纹使用 `table-row-stripe-bg`；选中行悬停使用 `table-row-selected-hover-bg`，不被普通 Hover 覆盖
- 结构化浮层头部使用 `popover-header-bg`，明暗模式分别检查它与表格背景的区分
- Card 和选项默认不增加装饰性边框；键盘焦点必须保留可见反馈
- 帮助与说明图标常态、Hover 和 Active 均保持透明背景，说明按钮使用 `link`，文字右侧放置说明图标，悬停不显示下划线，保留键盘焦点反馈；已有说明浮层时不重复显示原生 `title` 提示
- 默认阴影保持中性，柔光阴影从环境底色提取少量色温。`shadowStrength` 只调节投影强弱

## 扩展指南

### 增加预置主题

在 UI 库的 `themeProfiles` 中为每个配色 ID 配置预设。编辑器分别按配色 ID 和材质 ID 标记选中项。自定义主色时不勾选内置配色

单独增加品牌配色：

1. 在 `ThemeColorPresetId` 增加稳定 ID
2. 在 `themeColorPresets` 声明名称、描述与主色 Seed；需要独立底色时在 `PRESET_SURFACE_BACKGROUNDS` 中指定浅色和深色值
3. 不新增页面特判，确认预置可通过同一 `createTheme()` 派生
4. 在浅色、深色和系统模式下检查文本、浮层、Input、表格与图表

### 增加全局 Seed 或 Alias

1. 在唯一的 `theme/types.ts` 中声明 Seed、Map 或 Alias 字段
2. 在 `theme/core/normalize.ts` 定义合法输入边界
3. 在对应派生模块集中生成字段；普通 Map 字段会自动进入 `ThemeTokens` 完整输出
4. 如需 Tailwind utility，在 `codex-proxy-ui/src/styles/tailwind.css` 的 `@theme inline` 中映射
5. 只在确实需要用户控制时加入 Theme Editor；派生细节默认只读

### 增加 Component Token

1. 先确认全局 Alias 无法准确表达组件职责
2. 使用 `component[-part][-variant][-state]-property` 命名
3. 在 `ThemeComponentMap` 和 `deriveThemeComponentMap()` 中提供默认值；Token 编译器自动生成 CSS 变量
4. 需要开放编辑时，加入对应组件目录和可编辑白名单
5. 基础组件消费 Token，页面不得再写第二套局部常量

> [!WARNING]
> 不要把任意 HEX、阴影、尺寸或业务标识色加入 `styles/tokens.css` 作为“临时修复”。可换肤值必须进入派生链；
> 静态样式只保留主题无关的颜色基元和首帧安全 fallback

## 验证

基础检查与受影响页面的验收按 [贡献与审查](../CONTRIBUTING.md#界面验证) 执行。
对照前后截图复核是否改变了无关区域、增加重复说明或不必要的空白，帮助内容收进浮层后检查入口可发现性与展开状态。
修改主题派生、主题编辑器或共用组件的视觉行为时，按影响范围补充以下检查：

- 四个预置、自定义 HEX、浅色、深色和跟随系统模式
- 页面、容器、浮层、输入框、表格、分页、主按钮、选中态、焦点和品牌图标
- 草稿隔离、保存刷新恢复与 Teleport 弹窗
- 首页画板缩放清晰度、组件概览滚动、ECharts 网格线和 Skeleton 动效
- 键盘操作、颜色之外的选中反馈和 `prefers-reduced-motion`

局部页面改动只验证受影响的页面与状态，无需执行整套主题编辑器验收

## 上游参考

- [Ant Design 色彩规范](https://github.com/ant-design/ant-design/blob/621b63dff5641cd96afa5bec26ca18a389961db3/docs/spec/colors.zh-CN.md)
- [Ant Design 暗黑模式](https://github.com/ant-design/ant-design/blob/621b63dff5641cd96afa5bec26ca18a389961db3/docs/spec/dark.zh-CN.md)
- [Ant Design 主题定制](https://github.com/ant-design/ant-design/blob/621b63dff5641cd96afa5bec26ca18a389961db3/docs/react/customize-theme.zh-CN.md)
- [Seed 到 Map](https://github.com/ant-design/ant-design/blob/621b63dff5641cd96afa5bec26ca18a389961db3/components/theme/themes/shared/genColorMapToken.ts)
- [暗色色板角色](https://github.com/ant-design/ant-design/blob/621b63dff5641cd96afa5bec26ca18a389961db3/components/theme/themes/dark/colors.ts)
- [预设彩色角色](https://github.com/ant-design/ant-design/blob/621b63dff5641cd96afa5bec26ca18a389961db3/components/theme/util/genPresetColor.ts)
- [Colorful Tag 样式](https://github.com/ant-design/ant-design/blob/621b63dff5641cd96afa5bec26ca18a389961db3/components/tag/style/presetCmp.ts)
- [Map 到 Alias](https://github.com/ant-design/ant-design/blob/621b63dff5641cd96afa5bec26ca18a389961db3/components/theme/util/alias.ts)
- [`@ant-design/colors` 生成器](https://github.com/ant-design/ant-design-colors/blob/89b4a5b7e989b792610087abe855bf4a2fb1d322/src/generate.ts)

填充分层的实现参考：

- [Ant Design Filled Input](https://github.com/ant-design/ant-design/blob/db0488c167154941ce4686074ef69e757e1f3492/components/input/style/variants.ts)
- [Ant Design Table 填充合成与选中态](https://github.com/ant-design/ant-design/blob/db0488c167154941ce4686074ef69e757e1f3492/components/table/style/index.ts)
- [Element Plus Table 角色](https://github.com/element-plus/element-plus/blob/5ac2b162180d3922d77c50990bb40c2f02376796/packages/theme-chalk/src/common/var.scss)
- [Element Plus 暗色填充合成](https://github.com/element-plus/element-plus/blob/5ac2b162180d3922d77c50990bb40c2f02376796/packages/theme-chalk/src/dark/var.scss)
