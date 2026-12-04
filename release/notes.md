# v3.61.1-rc.6

## 问题修复

- OpenAI 请求显式指定 `reasoning.effort: none` 时，若所选账号的模型目录支持 `low` 但不支持 `none`，自动改用 `low`，并同步处理历史中的推理配置更新
- Antigravity 调用 Claude 时，同名并行工具的调用与结果数量一致且均缺失 ID，可按出现顺序补齐配对，修复下一轮请求因缺少工具 ID 失败的问题（#848）
