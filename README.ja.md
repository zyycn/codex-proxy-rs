<!-- prettier-ignore -->
<div align="center">

<img src="frontend/public/favicon.svg" alt="Codex Proxy RS" width="80" height="80" />

# Codex Proxy RS

[简体中文](README.md) · [English](README.en.md) · **日本語**

Rust 製のセルフホスト型 AI ゲートウェイ兼リバースプロキシ

Codex CLI、Claude Code、Grok Build、Antigravity を 1 つのゲートウェイに接続できます。各サービスの認証情報を利用者に渡さずに、複数のアカウントにリクエストを振り分け、キーごとに利用額の上限を設定できます。

[![CI](https://img.shields.io/github/actions/workflow/status/zyycn/codex-proxy-rs/ci.yml?label=CI&logo=github&logoColor=white&style=flat-square)](https://github.com/zyycn/codex-proxy-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/zyycn/codex-proxy-rs?display_name=tag&style=flat-square)](https://github.com/zyycn/codex-proxy-rs/releases)
[![GHCR](https://img.shields.io/badge/GHCR-codex--proxy--rs-2496ED?logo=docker&logoColor=white&style=flat-square)](https://github.com/zyycn/codex-proxy-rs/pkgs/container/codex-proxy-rs)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache%202.0-blue.svg?style=flat-square)](LICENSE)

[主な機能](#主な機能) · [デモ](#デモ) · [クイックスタート](#クイックスタート) · [スポンサー](#-スポンサー) · [ドキュメント](#ドキュメント) · [コントリビューター](#コントリビューター) · [スター数の推移](#スター数の推移) · [コミュニティ](#コミュニティ) · [支援](#プロジェクトへの支援)

</div>

## 主な機能

- **[プライバシー保護](docs/architecture.md#连接与上游身份)**　公式クライアントの動作を再現し、セッション ID の分離、機密情報のマスキング、アカウント別のプロキシ設定に対応します。
- **[低遅延の応答](docs/architecture.md#4-数据面请求生命周期)**　Rust の非同期ストリーミングと接続の再利用で、最初のトークンが届くまでの時間（TTFT）を短縮します。
- **[アクセス制御](docs/api.md#限额与调度)**　グループごとに利用できるモデルを指定し、Client Key ごとに同時リクエスト数、1 分あたりのリクエスト数、利用額の上限を設定できます。
- **[アカウント管理](docs/api.md#账号能力导入与-oauth)**　OpenAI（Codex）、xAI（Grok）、Google Antigravity のアカウントプールと API キーを一元管理できます。
- **[モデル API](docs/api.md#3-模型数据面与模型目录)**　Responses、Messages、GenAI のリクエストを元の形式で転送します。いずれも Chat Completions 経由で利用できます。
- **[プラグイン機能](docs/plugins.md)**　新しいプロバイダーを追加し、アカウントの選択ルールや管理画面を自由にカスタマイズできます。
- **[リクエストの振り分け](docs/api.md#智能调度)**　負荷、残りの利用枠、稼働状況に応じてアカウントを自動選択します。フェイルオーバーとラウンドロビンにも対応します。
- **[利用状況の確認](docs/api.md#key-用量与客户端配置)**　Client Key でログインすると、使用量の推移、予算の残額、リクエストごとの詳細をリアルタイムで確認できます。
- **[テーマのカスタマイズ](docs/theme.md)**　ライトモードとダークモードを切り替えられます。テーマの変更はすぐに反映されます。

## デモ

[デモ用のログイン情報](README.md#快速预览)を使って、[管理画面](https://codex-proxy-rs.ainz.cc)をお試しください。

## クイックスタート

Docker Engine、Docker Compose プラグイン、curl、OpenSSL をインストールした Linux ホスト（amd64 または arm64）で、次のコマンドを実行します。

```bash
curl -fsSL https://raw.githubusercontent.com/zyycn/codex-proxy-rs/main/deploy/install.sh -o install.sh && bash install.sh
```

1. インストール先のホストで `http://127.0.0.1:8080` を開き、インストール完了時に表示された管理者のユーザー名とパスワードでログインします。
2. 利用するサービスのアカウントを追加し、目的のモデルで接続をテストします。
3. 管理画面で Client Key を発行し、クライアントの API キー欄に入力します。クライアントが自動で追加するパスに合わせてベース URL を設定します。

| クライアントが追加するパス | ローカル環境のベース URL |
| --- | --- |
| `/responses` または `/chat/completions` | `http://127.0.0.1:8080/v1` |
| `/v1/messages` または `/v1beta/models/…` | `http://127.0.0.1:8080` |

別の端末から接続する場合は、`http://127.0.0.1:8080` を[公開用の HTTPS URL](deploy/README.md#公网访问) に置き換えてください。設定例は[クライアント設定ガイド](deploy/README.md#客户端配置)をご覧ください。

[インストールオプション](deploy/README.md#安装脚本选项) · [マルチノード構成](deploy/cluster.md) · [macOS 版](https://github.com/zyycn/codex-proxy-rs/releases) · [Windows へのインストール](deploy/README.md#windows-二进制部署) · [アップグレード](deploy/README.md#镜像升级与源码构建)

## 💗 スポンサー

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

## ドキュメント

以下のガイドは中国語で書かれています。

| 項目 | 関連資料 |
| --- | --- |
| デプロイと運用 | [インストール](deploy/README.md) · [外部公開](deploy/README.md#公网访问) · [トラブルシューティング](deploy/README.md#请求错误排查) · [バックアップと復元](deploy/README.md#备份与恢复) |
| API 連携 | [API リファレンス](docs/api.md) · [モデル一覧](docs/api.md#模型目录) · [モデルの料金設定](docs/api.md#模型定价) |
| プラグインの利用 | [インストールと設定](docs/plugins.md) |
| プラグイン開発 | [SDK](backend/crates/gateway-plugin/sdk/README.md) · [CLI](backend/apps/plugin-cli/README.md) · [公式サンプル](https://github.com/zyycn/codex-proxy-plugins/blob/main/README.md) |
| UI コンポーネント | [コンポーネントライブラリ](https://github.com/zyycn/codex-proxy-ui/blob/main/README.md) · [プレイグラウンド](https://zyycn.github.io/codex-proxy-ui/) |
| ゲートウェイ開発 | [ローカル開発](docs/development.md) · [アーキテクチャ](docs/architecture.md) · [管理画面のテーマ](docs/theme.md) · [データベースのマイグレーション](backend/migrations/README.md) |
| 開発への参加 | [コントリビューションガイド](CONTRIBUTING.md) |

## コントリビューター

[<img src="https://contrib.rocks/image?repo=zyycn/codex-proxy-rs&amp;columns=10" alt="GitHub でコントリビューターを表示" width="480">](https://github.com/zyycn/codex-proxy-rs/graphs/contributors)

## スター数の推移

<a href="https://simrepo.dera.page/#zyycn/codex-proxy-rs&amp;Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://simrepo.dera.page/svg?repos=zyycn/codex-proxy-rs&amp;type=Date&amp;theme=dark">
    <img src="https://simrepo.dera.page/svg?repos=zyycn/codex-proxy-rs&amp;type=Date" alt="Codex Proxy RS の GitHub スター数の推移" width="560">
  </picture>
</a>

## コミュニティ

[Telegram グループ][telegram-group]で交流できます。リリース情報は[公式チャンネル][telegram-channel]でお届けします。

[<img src="docs/community/telegram-qr.png" alt="Telegram グループの QR コード" width="138">][telegram-group]&nbsp;
[<img src="docs/community/telegram-channel-qr.png" alt="CPR 公式 Telegram チャンネルの QR コード" width="138">][telegram-channel]

[telegram-group]: https://t.me/+9tk761zbNAMyNWY9
[telegram-channel]: https://t.me/codex_proxy_rs

バグの報告や機能の提案は [GitHub Issues](https://github.com/zyycn/codex-proxy-rs/issues) で受け付けています。記載する内容については [Issue の投稿ガイド](CONTRIBUTING.md#提交-issue)をご覧ください。

開発者が気軽に交流できる場を提供してくださっている [LINUX DO](https://linux.do) に感謝します。

## プロジェクトへの支援

Codex Proxy RS がお役に立ったら、コーヒー 1 杯分のご支援をいただけるとうれしいです。

[![Ko-fi で支援する](docs/donations/ko-fi.svg)](https://ko-fi.com/zyycn)

[<img src="docs/donations/wechat-tips.png" alt="WeChat Pay の QR コード" width="138">](docs/donations/wechat-tips.png)&nbsp;
[<img src="docs/donations/alipay.png" alt="Alipay の QR コード" width="138">](docs/donations/alipay.png)

Codex Proxy RS は [Apache License 2.0](LICENSE) のもとで公開されています。
