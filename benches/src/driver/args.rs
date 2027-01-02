//! 压测驱动参数、回环地址约束和独立批次初始化

use std::{
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use reqwest::{Client, header::HeaderValue};
use serde::Serialize;

use crate::{
    scenarios::{Scenario, Target},
    upstream::Plan,
};

#[derive(clap::Args, Serialize)]
pub(crate) struct Args {
    /// 隔离网关地址，仅允许 http://127.0.0.1:端口
    #[arg(long)]
    #[serde(skip)]
    gateway: String,
    /// 本地上游根地址，不含 /v1
    #[arg(long)]
    #[serde(skip)]
    pub(super) upstream: String,
    #[arg(long)]
    model: Option<String>,
    #[arg(long, default_value = "p-bench")]
    provider: String,
    #[arg(long, value_enum, default_value = "http")]
    pub(super) scenario: Scenario,
    /// mixed 场景额外加入样例插件和管理查询
    #[arg(long)]
    pub(super) with_plugin: bool,
    /// 并发客户端数。设置 --rps 时为同时在途的上限
    #[arg(long, default_value = "4")]
    pub(super) concurrency: NonZeroUsize,
    /// 请求数，未指定 --duration 时默认 100
    #[arg(long, conflicts_with = "duration")]
    requests: Option<NonZeroU64>,
    /// 发包窗口（秒），结束后等待在途请求收尾
    #[arg(long)]
    pub(super) duration: Option<f64>,
    /// 每秒计划发包数，省略时每个客户端按完成进度发下一次请求
    #[arg(long)]
    pub(super) rps: Option<NonZeroU32>,
    #[arg(long, default_value_t = 0.0)]
    pub(super) cancel_rate: f64,
    #[arg(long, default_value_t = 1)]
    pub(super) cancel_ms: u64,
    #[arg(long, default_value_t = 0.0)]
    pub(super) disconnect_rate: f64,
    #[arg(long, default_value = "30000")]
    pub(super) timeout_ms: NonZeroU64,
    #[arg(long, default_value_t = 1)]
    pub(super) seed: u64,
    #[arg(long, value_parser=["http","ws"])]
    pub(super) expect_transport: Option<String>,
}

fn local(url: &str) -> Result<String> {
    let url = url.trim_end_matches('/');
    let port = url
        .strip_prefix("http://127.0.0.1:")
        .and_then(|value| value.parse::<u16>().ok());
    ensure!(port.is_some_and(|p| p != 0), "仅支持 http://127.0.0.1:端口");
    Ok(url.to_owned())
}

impl Args {
    pub(super) fn validate(&mut self) -> Result<()> {
        self.gateway = local(&self.gateway)?;
        self.upstream = local(&self.upstream)?;
        ensure!(
            self.provider.starts_with("p-")
                && self
                    .provider
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "无效的平台名称"
        );
        if let Some(seconds) = self.duration {
            ensure!(
                Duration::try_from_secs_f64(seconds)
                    .is_ok_and(|d| !d.is_zero() && Instant::now().checked_add(d).is_some()),
                "无效的持续秒数"
            );
        } else {
            self.requests = self.requests.or(NonZeroU64::new(100));
        }
        self.scenario.validate(
            self.with_plugin,
            self.requests.map(NonZeroU64::get),
            self.cancel_rate,
            self.disconnect_rate,
            self.expect_transport.as_deref(),
        )
    }

    pub(super) async fn prepare(&self) -> Result<Target> {
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let key = std::env::var("CPR_BENCH_KEY")
            .ok()
            .context("请使用 CPR_BENCH_KEY 设置测试网关的临时 Client Key")?;
        ensure!(!key.is_empty(), "未设置测试 Client Key");
        let mut auth = HeaderValue::from_str(&format!("Bearer {key}"))?;
        auth.set_sensitive(true);
        let admin_cookie = if self.with_plugin {
            let cookie = std::env::var("CPR_BENCH_COOKIE")
                .ok()
                .context("请设置临时管理员 CPR_BENCH_COOKIE")?;
            let session = cookie
                .split(';')
                .map(str::trim)
                .find(|part| {
                    part.strip_prefix("cpr_session=")
                        .is_some_and(|value| !value.is_empty())
                })
                .context("缺少管理员会话 Cookie")?;
            let mut value = HeaderValue::from_str(session)?;
            value.set_sensitive(true);
            Some(value)
        } else {
            None
        };
        let plan: Plan = http
            .post(format!("{}/benchmark/start", self.upstream))
            .timeout(Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(
            self.model
                .as_ref()
                .is_none_or(|model| model == &plan.config.model),
            "驱动与上游的 --model 不一致"
        );
        Ok(Target {
            http,
            auth,
            admin_cookie,
            gateway: self.gateway.clone(),
            provider: self.provider.clone(),
            plan,
        })
    }

    pub(super) fn planned(&self) -> Option<u64> {
        self.requests.map(NonZeroU64::get).or_else(|| {
            let rate = self.rps?.get();
            Some((self.duration? * f64::from(rate)).ceil() as u64)
        })
    }
}
