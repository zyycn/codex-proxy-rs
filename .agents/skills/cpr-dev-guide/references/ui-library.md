# UI 组件库

## 组件库开发与验收

`modules/ui/` 新增、补齐或对齐组件，先查[组件总览](../../../../modules/ui/playground/components/index.md)与[目录归属](#组件库目录检查)。主组件、公开子组件分别列明需求、参照、操作及预期，逐项实测。修复、审查限受影响路径

### 开发前对照

- **合同**　以用户指定范围与版本为准，默认参照 [Element Plus 2.14.10](https://github.com/element-plus/element-plus/tree/2.14.10/packages/components)。按[公开 API](../../../../modules/ui/playground/guide/conventions.md#公开-api)对照模型、属性名、类型、默认值、事件时机与参数、插槽及实例方法。完整对齐须区分未实现与未验证。业务组合用插槽或宿主封装，暂不增设自定义属性
- **交互**　对照同类组件及其示例，复用控件、样式与组合式函数。普通单选沿用选中样式和回显，不加对号。选择控件复用 Checkbox、Radio，保留键盘操作、可访问名称及选中语义
- **接入**　新增、迁移或删除公开组件后在库根执行 `pnpm generate:components`。核对所属入口、`src/index.ts`、`Z` 别名、类型与自动导入。按[组件类名](../../../../modules/ui/playground/guide/conventions.md#组件类名)检查 BEM、`@apply`、`layer(components)` 导入。默认及自定义 `classPrefix` 均比对 DOM 与构建 CSS。同步语言包、调用方、文档、示例和测试

### 按行为验证

按[交互规范](../../../../modules/ui/playground/guide/conventions.md#交互)先测无参默认值，再操作文档示例，核对显示、绑定值与事件。保留真实过渡，观察起止及过程中的内容与尺寸

| 能力 | 操作与判据 |
| --- | --- |
| 选择、搜索 | 空值、带选中值重开、输入、鼠标与键盘确认、清空。核对已选文字弱化、输入文字、箭头及清空按钮切换。多选查半选、禁用、折叠计数、删标签。单次操作仅提交一次 |
| 浮层 | 分别量取触发器、面板、搜索建议宽度。覆盖首次展开、展开下级、选中退出、取消、快速重开、窄屏边缘。退场无内容闪回，关闭后查焦点与重开状态 |
| 布局、拖动 | 调整视口与父容器，覆盖断点、方向、嵌套。量取拖动前、中、后尺寸，切换示例开关验证生效时机、限值、折叠与还原 |
| 拖动排序 | 先查 `useSortableList`。测让位、快速松手、逆序与减少动效，核对画面、模型、事件索引一致 |
| 表单、异步 | 外部回填、修改、重置、禁用、校验。快速切换、失败重试及关闭后，旧响应不得覆盖新状态 |

按[视觉状态与动效](../../../../modules/ui/playground/guide/conventions.md#视觉状态与动效)查明暗主题、窄屏及键盘焦点。默认无边，分隔用 Divider 或分隔色。差异追查各入口与复用处，在所属层补行为测试

按需执行[文档检查](#组件文档检查)与[入口验证](#组件库目录检查)。逐组件列明实测、保留差异与缺口

## 组件文档检查

新增组件或修改组件页、示例、公开接口，依[组件文档格式](../../../../modules/ui/playground/guide/conventions.md#组件文档格式)与[文档与示例](../../../../modules/ui/playground/guide/conventions.md#文档与示例)，参照 [Upload](../../../../modules/ui/playground/components/upload.md#api)、[Cascader](../../../../modules/ui/playground/components/cascader.md#api)

- 查总览、侧栏、子组件入口与锚点。保留有效示例与原锚点。展开源码，核对预览同源、公开导入及操作可复现
- 标题下一句用途，路径、步骤与限制归示例或 API。按公开组件分节，属性、事件、插槽、实例分表，区分实例方法与可读属性。页末用「选择器 / 位置」表列明 CSS 层级、状态及浮层挂载点
- 据源码核对参数、默认值、插槽回退、实例返回值。库根执行 `pnpm build:playground`，查表头与链接。宽屏正文占满两侧导航间的可用空间，布局示例用 `<DemoExample wide>`，紧凑控件保持原宽。窄屏长表格限表内滚动

## 组件库目录检查

依[目录归属](../../../../modules/ui/docs/architecture.md#目录归属)，主组件置于组件根目录，公开子组件走所属入口，私有实现不导出。通用能力归 `src/shared/`，领域上下文归提供方，全局配置归 `config-provider/`。指令与服务分别用 `directive.ts`、`service.ts`

- **目录或入口**　核对旧引用、根入口、按需入口、公开类型与示例。库内执行 `pnpm exec vitest run tests/architecture.test.ts` 及受影响测试
- **公开类型或导出**　库内依次执行 `pnpm build`、`pnpm exec tsc -p tests/consumer`、`node tests/consumer/check-package.mjs`。涉及宿主时用源码联调
