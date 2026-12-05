# v3.62.1-rc.1

## 问题修复

- OpenAI OAuth 账号的访问令牌在到期前收到模型请求 401 时，有刷新令牌的账号会先自动续期。新令牌在首次成功请求前再次被拒时，才将凭据标记为过期（#853）
- 手动和后台续期遇到并发 Cookie 写入时，可正确保存新令牌，并避免重复使用已轮换的刷新令牌
- 并发模型请求返回时，较早请求的成功响应会保留核对期间新收到的 401 和风控失败记录

<!-- cpr-release:generated -->
## Linux 一键安装（Docker Compose）

```bash
curl -fsSLO https://raw.githubusercontent.com/zyycn/codex-proxy-rs/v3.62.1-rc.1/deploy/install.sh && CPR_RELEASE_TAG=v3.62.1-rc.1 bash install.sh
```

## 📚 文档

- [GitHub 仓库](https://github.com/zyycn/codex-proxy-rs)
- [部署指南](https://github.com/zyycn/codex-proxy-rs/blob/v3.62.1-rc.1/deploy/README.md)

## What's Changed
* fix(openai): preserve OAuth recovery and token rotation by @think-back in https://github.com/zyycn/codex-proxy-rs/pull/853


**Full Changelog**: https://github.com/zyycn/codex-proxy-rs/compare/v3.62.0...v3.62.1-rc.1

## 其他提交
* fix(release): freeze complete notes and expose backend validation ([b20b0e201](https://github.com/zyycn/codex-proxy-rs/commit/b20b0e2013f1238cc1290e826ff8332e9bfbf2c7))
* fix(openai): clear only recovery feedback observed before success ([72e82c565](https://github.com/zyycn/codex-proxy-rs/commit/72e82c565e15d35e0ca7b1a39f74e4295bb292e3))
* docs(release): base stable version bumps on changes since the last stable release ([b987cca4a](https://github.com/zyycn/codex-proxy-rs/commit/b987cca4aa0fe663132fc9d082e4712a0d00d4f2))
<!-- /cpr-release:generated -->
