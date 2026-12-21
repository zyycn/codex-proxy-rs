# v3.68.0-rc.3

## 优化改进

- Antigravity CLI 默认版本更新至 1.6.1
- Antigravity CLI 原生 OAuth 请求可根据轨迹信息补齐会话和步骤标识
- Antigravity OAuth 请求不再向上游转发反向代理、浏览器环境和本地会话标识等请求头
- 优化侧栏展开与收起时的过渡动画
- 提高浅色主题下春节烟花的可见度

## 问题修复

- 修复刷新 Antigravity CLI 版本时误判 1.6.1 安装包无效的问题
- 修复 Google 未返回套餐描述时，Gemini Team Standard 和 Team Premium 显示为“未知套餐”的问题
- 修复关闭弹窗或抽屉后，下拉菜单和气泡提示仍留在页面上的问题
- 修复连接池设置中数字输入框变窄、数值居中的问题
