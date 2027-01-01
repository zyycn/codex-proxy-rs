<!-- prettier-ignore -->
<div align="center">

<img src="frontend/public/favicon.svg" alt="Codex Proxy RS" width="80" height="80" />

# Codex Proxy RS

**简体中文** · [English](README.en.md) · [日本語](README.ja.md)

基于 Rust 的自托管 AI 网关与反向代理，支持多账号调度、模型权限管理和用量统计

[![CI](https://img.shields.io/github/actions/workflow/status/zyycn/codex-proxy-rs/ci.yml?label=CI&logo=github&logoColor=white&style=flat-square)](https://github.com/zyycn/codex-proxy-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/zyycn/codex-proxy-rs?display_name=tag&style=flat-square)](https://github.com/zyycn/codex-proxy-rs/releases)
[![GHCR](https://img.shields.io/badge/GHCR-codex--proxy--rs-2496ED?logo=docker&logoColor=white&style=flat-square)](https://github.com/zyycn/codex-proxy-rs/pkgs/container/codex-proxy-rs)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache%202.0-blue.svg?style=flat-square)](LICENSE)

[核心功能](#核心功能) · [快速预览](#快速预览) · [快速开始](#快速开始) · [赞助商](#-赞助商) · [文档](#文档) · [贡献者](#贡献者) · [Star History](#star-history) · [社区](#社区) · [支持项目](#支持项目) · [许可证](#许可证)

</div>

## 核心功能

- **[高匿反代](docs/architecture.md#连接与上游身份)**　仿真官方客户端，支持会话防关联、隐私脱敏与独立代理
- **[极速响应](docs/architecture.md#4-数据面请求生命周期)**　Rust 异步流式透传与长连接复用，超低首字延迟（TTFT）
- **[访问控制](docs/api.md#限额与调度)**　分组级模型授权，支持 Key 级并发、限流与预算配额
- **[账号接入](docs/api.md#账号能力导入与-oauth)**　纳管 OpenAI（Codex）、xAI（Grok）、Google Antigravity 号池与 API Key
- **[模型接口](docs/api.md#3-模型数据面与模型目录)**　原生透传 Responses / Messages / GenAI，兼容 Chat Completions
- **[插件体系](docs/plugins.md)**　丰富的插件能力，接入新平台、定制调度策略、打造专属管理界面
- **[账号调度](docs/api.md#智能调度)**　按负载、余量与健康度智能选路，支持故障转移与轮询
- **[用量查询](docs/api.md#key-用量与客户端配置)**　在 Key 自助看板查看内置平台的调用明细、用量趋势和费用
- **[设计美学](docs/theme.md)**　现代设计语言，支持深浅模式与实时换肤

## 快速预览

| 登录信息 | 默认值 |
| --- | --- |
| 地址 | <https://codex-proxy-rs.ainz.cc> |
| 账号 | `admin@cpr.local` |
| 密码 | `039c18de2aeac46d23ead7766bb07bbbe3747233c66a128e` |

## 快速开始

在已安装 Docker Engine、Docker Compose Plugin、curl 和 OpenSSL 的 Linux amd64/arm64 主机上运行

```bash
curl -fsSL https://raw.githubusercontent.com/zyycn/codex-proxy-rs/main/deploy/install.sh -o install.sh && bash install.sh
```

首次安装后，从部署主机访问 `http://127.0.0.1:8080`，用脚本输出的管理员账号和密码登录。按[客户端配置](deploy/README.md#客户端配置)添加上游账号、创建 Client Key 并接入客户端

[安装脚本选项](deploy/README.md#安装脚本选项) · [多节点部署](deploy/cluster.md) · [macOS 发行包](https://github.com/zyycn/codex-proxy-rs/releases) · [Windows 安装](deploy/README.md#windows-二进制部署) · [已有部署升级](deploy/README.md#镜像升级与源码构建)

## 💗 赞助商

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

## 文档

| 主题 | 文档 |
| --- | --- |
| 部署与运维 | [安装与配置](deploy/README.md) · [公网访问](deploy/README.md#公网访问) · [请求排查](deploy/README.md#请求错误排查) · [备份与恢复](deploy/README.md#备份与恢复) |
| 接口集成 | [API 参考](docs/api.md) · [模型目录](docs/api.md#模型目录) · [模型定价](docs/api.md#模型定价) |
| 使用插件 | [安装、配置与使用](docs/plugins.md) |
| 开发插件 | [SDK 与合同](backend/crates/gateway-plugin/sdk/README.md) · [插件开发 CLI](backend/apps/plugin-cli/README.md) · [官方示例](https://github.com/zyycn/codex-proxy-plugins/blob/main/README.md) |
| 开发共用组件 | [组件库说明](https://github.com/zyycn/codex-proxy-ui/blob/main/README.md) · [组件参考](https://github.com/zyycn/codex-proxy-ui/blob/main/playground/components/index.md) · [Playground](https://zyycn.github.io/codex-proxy-ui/) |
| 开发宿主 | [开发与源码联调](docs/development.md) · [系统架构](docs/architecture.md) · [管理端主题](docs/theme.md) · [数据库迁移](backend/migrations/README.md) |
| 参与协作 | [贡献、审查与验证](CONTRIBUTING.md) |

## 贡献者

[<img src="https://contrib.rocks/image?repo=zyycn/codex-proxy-rs&amp;columns=10" alt="查看 GitHub 贡献者列表" width="480">](https://github.com/zyycn/codex-proxy-rs/graphs/contributors)

## Star History

<a href="https://simrepo.dera.page/#zyycn/codex-proxy-rs&amp;Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://simrepo.dera.page/svg?repos=zyycn/codex-proxy-rs&amp;type=Date&amp;theme=dark">
    <img src="https://simrepo.dera.page/svg?repos=zyycn/codex-proxy-rs&amp;type=Date" alt="Codex Proxy RS 的 GitHub Star 增长趋势" width="560">
  </picture>
</a>

## 社区

点击或扫码加入 Telegram 群 [小酒馆][telegram-group]，订阅 [官方频道][telegram-channel] 获取版本更新

[<img src="docs/community/telegram-qr.png" alt="扫码加入小酒馆 Telegram 群" width="138">][telegram-group]&nbsp;
[<img src="docs/community/telegram-channel-qr.png" alt="扫码订阅 CPR 官方频道" width="138">][telegram-channel]

[telegram-group]: https://t.me/+9tk761zbNAMyNWY9
[telegram-channel]: https://t.me/codex_proxy_rs

问题反馈与功能建议请使用 [GitHub Issues](https://github.com/zyycn/codex-proxy-rs/issues)，填写要求见 [贡献说明](CONTRIBUTING.md#提交-issue)

感谢 [LINUX DO](https://linux.do) 社区提供开放、友善的技术交流平台

## 支持项目

如果 Codex Proxy RS 帮助到你了，欢迎请我喝杯咖啡 ☕

[![Support me on Ko-fi](docs/donations/ko-fi.svg)](https://ko-fi.com/zyycn)

[<img src="docs/donations/wechat-tips.png" alt="WeChat appreciation code" width="138">](docs/donations/wechat-tips.png)&nbsp;
[<img src="docs/donations/alipay.png" alt="Alipay QR code" width="138">](docs/donations/alipay.png)

## 许可证

本项目基于 [Apache License 2.0](LICENSE) 开源
