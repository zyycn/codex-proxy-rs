<!-- prettier-ignore -->
<div align="center">

<img src="frontend/public/favicon.svg" alt="Codex Proxy RS" width="80" height="80" />

# Codex Proxy RS

[简体中文](README.md) · **English** · [日本語](README.ja.md)

A self-hosted AI gateway and reverse proxy written in Rust

Connect Codex CLI, Claude Code, Grok Build, and Antigravity to one gateway. Route requests across multiple accounts and set spending limits without sharing upstream credentials.

[![CI](https://img.shields.io/github/actions/workflow/status/zyycn/codex-proxy-rs/ci.yml?label=CI&logo=github&logoColor=white&style=flat-square)](https://github.com/zyycn/codex-proxy-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/zyycn/codex-proxy-rs?display_name=tag&style=flat-square)](https://github.com/zyycn/codex-proxy-rs/releases)
[![GHCR](https://img.shields.io/badge/GHCR-codex--proxy--rs-2496ED?logo=docker&logoColor=white&style=flat-square)](https://github.com/zyycn/codex-proxy-rs/pkgs/container/codex-proxy-rs)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache%202.0-blue.svg?style=flat-square)](LICENSE)

[Features](#features) · [Live demo](#live-demo) · [Quick start](#quick-start) · [Sponsors](#-sponsors) · [Docs](#documentation) · [Contributors](#contributors) · [Star History](#star-history) · [Community](#community) · [Support](#support-the-project)

</div>

## Features

- **[Privacy-focused proxy](docs/architecture.md#连接与上游身份)** — Emulate official clients, isolate session IDs, redact sensitive data, and assign a proxy to each account.
- **[Low latency](docs/architecture.md#4-数据面请求生命周期)** — Asynchronous streaming in Rust and connection reuse reduce time to first token (TTFT).
- **[Access control](docs/api.md#限额与调度)** — Grant model access by group and set concurrency, rate, and spending limits per Client Key.
- **[Upstream accounts](docs/api.md#账号能力导入与-oauth)** — Manage account pools and API keys for OpenAI (Codex), xAI (Grok), and Google Antigravity.
- **[Model APIs](docs/api.md#3-模型数据面与模型目录)** — Forward Responses, Messages, and GenAI requests in their native formats, or use Chat Completions with all three.
- **[Plugin system](docs/plugins.md)** — Add providers, customize account scheduling, and build your own admin pages.
- **[Account routing](docs/api.md#智能调度)** — Route requests by load, remaining quota, and account health, with support for automatic failover and round-robin routing.
- **[Usage dashboard](docs/api.md#key-用量与客户端配置)** — Sign in with a Client Key to track usage trends, remaining budget, and individual requests in real time.
- **[Custom themes](docs/theme.md)** — Switch between light and dark modes and apply theme changes instantly.

## Live demo

Explore the [live dashboard](https://codex-proxy-rs.ainz.cc) with the [demo credentials](README.md#快速预览).

## Quick start

Run the installer on a Linux host (amd64 or arm64) with Docker Engine, the Docker Compose plugin, curl, and OpenSSL installed.

```bash
curl -fsSL https://raw.githubusercontent.com/zyycn/codex-proxy-rs/main/deploy/install.sh -o install.sh && bash install.sh
```

1. Open `http://127.0.0.1:8080` on the host and sign in with the administrator credentials printed by the installer.
2. Add an upstream account and test the connection with the model you want to use.
3. Create a Client Key and enter it in your client's API key field. Choose the base URL based on the path your client appends.

| Path appended by the client | Local base URL |
| --- | --- |
| `/responses` or `/chat/completions` | `http://127.0.0.1:8080/v1` |
| `/v1/messages` or `/v1beta/models/…` | `http://127.0.0.1:8080` |

For remote clients, replace `http://127.0.0.1:8080` with your [public HTTPS URL](deploy/README.md#公网访问). See the [client configuration guide](deploy/README.md#客户端配置) for examples.

[Installer options](deploy/README.md#安装脚本选项) · [Multi-node deployment](deploy/cluster.md) · [macOS releases](https://github.com/zyycn/codex-proxy-rs/releases) · [Windows installation](deploy/README.md#windows-二进制部署) · [Upgrades](deploy/README.md#镜像升级与源码构建)

## 💗 Sponsors

<table>
  <tr>
    <td width="24%" align="center"><a href="https://modelflare.dev/sign-up?utm_source=github&amp;utm_campaign=cpr"><img src="docs/sponsors/modelflare.jpg" alt="Modelflare" width="100%"></a></td>
    <td>
      <a href="https://modelflare.dev/sign-up?utm_source=github&amp;utm_campaign=cpr">Modelflare</a> —— 满血稳定不掺水，低成本享受全球 SOTA 模型<br>
      站点由美国 LLC 主体 Havenbyte LLC 运营，支持 GPT、Claude、Gemini、Grok 及图片/视频等 80+ 模型，支持全球（含大陆）正规商务合作及相关企业咨询。<br>
      <strong>缓存补偿</strong>　部分 OpenAI 价格优先、稳定和高级分组提供每日 65%、75%、85% 的缓存命中率保障，符合条件的请求没达到目标的，平台补偿差额，结算后可在用量看板查看。<br>
      <strong>特惠活动</strong>　单笔充值 US$20 即可解锁 0.015 倍价格倍率的 GPT 特惠分组，单笔充值 US$50 即可解锁 0.1 倍价格倍率的 Claude 特惠分组。通过<a href="https://modelflare.dev/sign-up?utm_source=github&amp;utm_campaign=cpr">专属链接注册领 0.25 美金</a>。
    </td>
  </tr>
  <tr>
    <td width="24%" align="center"><a href="https://api.muteki.site/register?aff=CPR"><img src="docs/sponsors/marucode.jpg" alt="MaruCode" width="100%"></a></td>
    <td><a href="https://api.muteki.site/register?aff=CPRS">MaruCode</a> ——偶尔做做慈善的小破站 API，站内 🍟每周星期四 会做 限时倍率活动 ，目前已运营半年有余，大群3K人，主打稳定、欢迎高校、企业等合作，感谢🙇，自营号池，不搞充值营销套路，主要提供 Codex（GPT 6.3 Astra）、Claude (Claude Opus 5.5)、GPT Image 2.6 等主流模型，支持 <strong>WebSocket 协议</strong>，明码标价倍率(Codex 0.045x, CC 0.25x)，实时汇率，支持检测模型指纹！</td>
  </tr>
  <tr>
    <td width="24%" align="center"><a href="https://www.ipwo.net/?ref=GitHubcodexproxyrs"><img src="docs/sponsors/ipwo.jpg" alt="IPWO" width="100%"></a></td>
    <td>
      <a href="https://www.ipwo.net/?ref=GitHubcodexproxyrs">IPWO</a>住宅代理支持 HTTP(S)、SOCKS5、国家及城市定位和灵活会话配置。<br>
      拥有覆盖 195+ 国家和地区住宅代理资源。<br>
      提供动态住宅代理与静态住宅代理与不限量代理，适用于 API 访问、网络测试及合规数据采集，动态代理<strong>2GB无门槛免费测试</strong>，静态代理低至<strong>9.9元/月/条</strong>。<br>
      优惠码：<code>0205</code>
    </td>
  </tr>
</table>

## Documentation

The detailed guides below are in Chinese.

| Topic | Resources |
| --- | --- |
| Deployment | [Installation](deploy/README.md) · [Public access](deploy/README.md#公网访问) · [Troubleshooting](deploy/README.md#请求错误排查) · [Backup and recovery](deploy/README.md#备份与恢复) |
| API integration | [API reference](docs/api.md) · [Model catalog](docs/api.md#模型目录) · [Model pricing](docs/api.md#模型定价) |
| Using plugins | [Installation and configuration](docs/plugins.md) |
| Building plugins | [SDK](backend/crates/gateway-plugin/sdk/README.md) · [CLI](backend/apps/plugin-cli/README.md) · [Official examples](https://github.com/zyycn/codex-proxy-plugins/blob/main/README.md) |
| UI components | [Component library](https://github.com/zyycn/codex-proxy-ui/blob/main/README.md) · [Playground](https://zyycn.github.io/codex-proxy-ui/) |
| Gateway development | [Local development](docs/development.md) · [Architecture](docs/architecture.md) · [Admin UI themes](docs/theme.md) · [Database migrations](backend/migrations/README.md) |
| Contributing | [Contribution guidelines](CONTRIBUTING.md) |

## Contributors

[<img src="https://contrib.rocks/image?repo=zyycn/codex-proxy-rs&amp;columns=10" alt="View contributors on GitHub" width="480">](https://github.com/zyycn/codex-proxy-rs/graphs/contributors)

## Star History

<a href="https://simrepo.dera.page/#zyycn/codex-proxy-rs&amp;Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://simrepo.dera.page/svg?repos=zyycn/codex-proxy-rs&amp;type=Date&amp;theme=dark">
    <img src="https://simrepo.dera.page/svg?repos=zyycn/codex-proxy-rs&amp;type=Date" alt="GitHub star history for Codex Proxy RS" width="560">
  </picture>
</a>

## Community

Join the [Telegram group][telegram-group] for discussions or subscribe to the [official channel][telegram-channel] for release notes.

[<img src="docs/community/telegram-qr.png" alt="Telegram group QR code" width="138">][telegram-group]&nbsp;
[<img src="docs/community/telegram-channel-qr.png" alt="CPR official Telegram channel QR code" width="138">][telegram-channel]

[telegram-group]: https://t.me/+9tk761zbNAMyNWY9
[telegram-channel]: https://t.me/codex_proxy_rs

Report bugs and request features through [GitHub Issues](https://github.com/zyycn/codex-proxy-rs/issues). See the [issue guidelines](CONTRIBUTING.md#提交-issue) for what to include.

Thanks to [LINUX DO](https://linux.do) for supporting an open and welcoming developer community.

## Support the project

If Codex Proxy RS helps you, you can support development by buying me a coffee.

[![Support me on Ko-fi](docs/donations/ko-fi.svg)](https://ko-fi.com/zyycn)

[<img src="docs/donations/wechat-tips.png" alt="WeChat appreciation code" width="138">](docs/donations/wechat-tips.png)&nbsp;
[<img src="docs/donations/alipay.png" alt="Alipay QR code" width="138">](docs/donations/alipay.png)

Codex Proxy RS is licensed under the [Apache License 2.0](LICENSE).
