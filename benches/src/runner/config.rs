//! 内置方案随工具编译。自定义方案替换同类型文件，命令行参数最后生效。

use std::{fs, path::PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::{Command, scenarios::Scenario};

#[derive(Args, Default)]
pub(crate) struct Output {
    /// 自定义 TOML 场景文件
    #[arg(long)]
    config: Option<PathBuf>,
    /// 新报告目录，拒绝覆盖已有结果
    #[arg(long)]
    pub output: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct Core {
    #[command(flatten)]
    common: Output,
    #[arg(long)]
    size: Option<String>,
    #[arg(long)]
    iterations: Option<u32>,
}

#[derive(Args)]
pub(crate) struct StdioBench {
    #[command(flatten)]
    common: Output,
    /// 各组轮数，1 至 1000，默认 10
    #[arg(long)]
    iterations: Option<u32>,
    /// 请求并发，2 至 16，默认 4。流式组固定为 100 路
    #[arg(long)]
    concurrency: Option<u32>,
}

#[derive(Args)]
pub(crate) struct Database {
    #[command(flatten)]
    common: Output,
    #[arg(long)]
    rows: Option<u64>,
    #[arg(long)]
    dataset: Option<String>,
    #[arg(long)]
    iterations: Option<u32>,
}

#[derive(Args, Default)]
pub(crate) struct Quick {
    #[command(flatten)]
    common: Output,
    /// 使用指定的本机可执行文件，跳过网关构建
    #[arg(long)]
    pub gateway_bin: Option<PathBuf>,
    /// 安装受信任的样例 Provider 包，加入插件场景
    #[arg(long)]
    pub plugin: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct Request {
    #[command(flatten)]
    pub setup: Quick,
    #[arg(long, value_delimiter = ',', value_parser = parse_scenario)]
    scenarios: Vec<Scenario>,
    #[arg(long)]
    concurrency: Option<u32>,
    #[arg(long)]
    rps: Option<u32>,
    #[arg(long, conflicts_with = "duration")]
    requests: Option<u64>,
    /// 如 30s、10m、6h
    #[arg(long,value_parser=duration)]
    duration: Option<u64>,
    #[arg(long)]
    warmup: Option<u32>,
    #[arg(long)]
    cancel_rate: Option<f64>,
    #[arg(long)]
    disconnect_rate: Option<f64>,
}

fn parse_scenario(value: &str) -> Result<Scenario, String> {
    Scenario::from_str(value, false).map_err(|_| format!("场景无效 {value}"))
}

fn duration(value: &str) -> Result<u64> {
    let (seconds, multiplier) = match value.as_bytes().last() {
        Some(b'h') => (&value[..value.len() - 1], 3600),
        Some(b'm') => (&value[..value.len() - 1], 60),
        Some(b's') => (&value[..value.len() - 1], 1),
        _ => (value, 1),
    };
    seconds
        .parse::<u64>()?
        .checked_mul(multiplier)
        .context("持续时间超出范围")
}

#[derive(Args)]
pub(crate) struct Compare {
    #[command(flatten)]
    pub request: Request,
    #[arg(long)]
    pub base: String,
    /// Git 提交，或显式使用 WORKTREE 测量当前工作树
    #[arg(long, default_value = "HEAD")]
    pub head: String,
    #[arg(long, default_value_t=3, value_parser=clap::value_parser!(u32).range(1..=100))]
    pub rounds: u32,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Plan {
    pub scenarios: Vec<Scenario>,
    pub warmup: u32,
    pub concurrency: u32,
    pub requests: Option<u64>,
    pub duration: Option<u64>,
    pub rps: Option<u32>,
    pub cancel_rate: f64,
    pub disconnect_rate: f64,
    pub first_byte_ms: u64,
    pub first_token_ms: u64,
    pub chunk_ms: u64,
    pub bytes: Option<u32>,
    pub chunks: Option<u32>,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub websocket_upstream: Option<bool>,
    pub rows: u64,
    pub dataset: String,
    pub size: String,
    pub iterations: u32,
}

pub(super) struct Run<'a> {
    pub suite: &'static str,
    pub plan: Plan,
    pub setup: Option<&'a Quick>,
    pub output: Option<&'a PathBuf>,
}

impl Plan {
    pub(super) fn request_count(&self, scenario: Scenario) -> Option<u64> {
        // 样例实例最多保留 64 个任务。独立驱动直接传入的超限请求仍应拒绝。
        self.requests.map(|n| match scenario {
            Scenario::PluginJob => n.min(64),
            _ => n,
        })
    }

    pub(super) fn expected_transport(&self, scenario: Scenario) -> Option<&'static str> {
        if scenario.is_plugin() || scenario == Scenario::MiddlewareTimeout {
            return None;
        }
        Some(if self.websocket_upstream == Some(true) {
            "ws"
        } else {
            "http"
        })
    }

    pub(super) fn load(command: &Command) -> Result<Run<'_>> {
        let (name, source, setup, common) = match command {
            Command::Quick(q) => (
                "quick",
                include_str!("../../profiles/quick.toml"),
                Some(q),
                &q.common,
            ),
            Command::Core(c) => (
                "core",
                include_str!("../../profiles/core.toml"),
                None,
                &c.common,
            ),
            Command::Database(d) => (
                "database",
                include_str!("../../profiles/database.toml"),
                None,
                &d.common,
            ),
            Command::Stdio(s) => (
                "stdio",
                include_str!("../../profiles/stdio.toml"),
                None,
                &s.common,
            ),
            Command::Middleware(m) => (
                "middleware",
                include_str!("../../profiles/middleware.toml"),
                Some(&m.setup),
                &m.setup.common,
            ),
            Command::Request(r) => (
                "request",
                include_str!("../../profiles/request.toml"),
                Some(&r.setup),
                &r.setup.common,
            ),
            Command::Soak(r) => (
                "soak",
                include_str!("../../profiles/soak.toml"),
                Some(&r.setup),
                &r.setup.common,
            ),
            Command::Compare(c) => (
                "compare",
                include_str!("../../profiles/request.toml"),
                Some(&c.request.setup),
                &c.request.setup.common,
            ),
            _ => unreachable!(),
        };
        let plugin = setup.is_some_and(|q| q.plugin.is_some());
        let custom = common.config.as_ref().map(fs::read_to_string).transpose()?;
        let mut p: Self = toml::from_str(custom.as_deref().unwrap_or(source))?;
        let mut selected = custom.is_some();
        match command {
            Command::Middleware(m) => {
                ensure!(!plugin, "middleware 仅使用基准自带的 SDK 程序");
                p.requests = m.requests.or(p.requests);
                p.warmup = m.warmup.unwrap_or(p.warmup);
                p.concurrency = m.concurrency.unwrap_or(p.concurrency);
                m.validate(&p)?;
            }
            Command::Stdio(s) => {
                p.iterations = s.iterations.unwrap_or(p.iterations);
                p.concurrency = s.concurrency.unwrap_or(p.concurrency);
                ensure!(
                    (1..=1000).contains(&p.iterations),
                    "stdio 轮数应为 1 至 1000"
                );
                ensure!((2..=16).contains(&p.concurrency), "stdio 并发应为 2 至 16");
            }
            Command::Database(d) => {
                if let Some(rows) = d.rows {
                    p.rows = rows;
                }
                if let Some(dataset) = &d.dataset {
                    p.dataset.clone_from(dataset);
                }
                if let Some(n) = d.iterations {
                    p.iterations = n;
                }
            }
            Command::Core(c) => {
                if let Some(size) = &c.size {
                    p.size.clone_from(size);
                }
                if let Some(n) = c.iterations {
                    p.iterations = n;
                }
            }
            Command::Request(r)
            | Command::Soak(r)
            | Command::Compare(Compare { request: r, .. }) => {
                if !r.scenarios.is_empty() {
                    p.scenarios.clone_from(&r.scenarios);
                    selected = true;
                }
                if let Some(c) = r.concurrency {
                    p.concurrency = c;
                }
                if let Some(n) = r.warmup {
                    p.warmup = n;
                }
                if r.requests.is_some() || r.duration.is_some() {
                    p.requests = r.requests;
                    p.duration = r.duration;
                }
                p.rps = r.rps.or(p.rps);
                if let Some(rate) = r.cancel_rate {
                    p.cancel_rate = rate;
                }
                if let Some(rate) = r.disconnect_rate {
                    p.disconnect_rate = rate;
                }
            }
            _ => {}
        }
        if plugin && !selected && p.duration.is_none() {
            p.scenarios.extend(
                Scenario::value_variants()
                    .iter()
                    .copied()
                    .filter(|s| s.is_plugin()),
            );
        }
        ensure!(
            !matches!(command, Command::Compare(_))
                || setup.is_none_or(|q| q.gateway_bin.is_none()),
            "版本比较需要构建两个版本，请移除 --gateway-bin"
        );
        if matches!(name, "core" | "quick") {
            ensure!(
                matches!(p.size.as_str(), "small" | "medium" | "large" | "extreme"),
                "无效的 Core 规模"
            );
        }
        if matches!(name, "database" | "quick") {
            ensure!(
                (1_000..=10_000_000).contains(&p.rows)
                    && matches!(p.dataset.as_str(), "builtin" | "mixed" | "both"),
                "数据库规模应为 1000 至 10000000，数据集应为 builtin、mixed 或 both"
            );
        }
        if matches!(name, "database" | "quick" | "core") {
            ensure!((1..=100_000).contains(&p.iterations), "无效的迭代次数");
        }
        if setup.is_some() {
            ensure!(
                !p.scenarios.is_empty() && (1..=10_000).contains(&p.concurrency),
                "需要有效场景及并发数"
            );
            ensure!(
                p.rps != Some(0)
                    && p.requests.is_some() != p.duration.is_some()
                    && p.requests != Some(0)
                    && p.duration.is_none_or(|n| (1..=86400).contains(&n)),
                "请设置正请求数或 1 至 86400 秒时长，指定速率时须为正"
            );
            let requires_ws = p
                .scenarios
                .iter()
                .any(|s| matches!(s, Scenario::Ws | Scenario::Mixed));
            // WS 新链需要支持连接内续接的账号，整轮固定上游传输。
            ensure!(
                !requires_ws || p.websocket_upstream != Some(false),
                "ws 与 mixed 需要 WebSocket 上游"
            );
            p.websocket_upstream.get_or_insert(requires_ws);
            for (i, &scenario) in p.scenarios.iter().enumerate() {
                ensure!(
                    !p.scenarios[..i].contains(&scenario),
                    "场景重复 {}",
                    scenario.as_str()
                );
                ensure!(
                    scenario != Scenario::MiddlewareTimeout,
                    "超时校验仅用于 middleware"
                );
                ensure!(!scenario.is_plugin() || plugin, "插件场景必须提供 --plugin");
                ensure!(
                    scenario != Scenario::Retry || p.scenarios.len() == 1,
                    "换号场景需要单独运行"
                );
                scenario.validate(
                    scenario == Scenario::Mixed && plugin,
                    p.request_count(scenario),
                    p.cancel_rate,
                    p.disconnect_rate,
                    p.expected_transport(scenario),
                )?;
            }
        }
        Ok(Run {
            suite: name,
            plan: p,
            setup,
            output: common.output.as_ref(),
        })
    }
}
