//! 为每个矩阵项分配独立网关，复用请求驱动、回环上游和排空对账

mod package;
mod probes;

use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};

use super::{Plan, Quick, request};
use crate::{environment::Admin, scenarios::Scenario};

#[derive(Args)]
pub(crate) struct Middleware {
    #[command(flatten)]
    pub(super) setup: Quick,
    /// 默认运行全部矩阵项
    #[arg(long, value_delimiter = ',')]
    cases: Vec<Case>,
    /// 普通矩阵项的请求数
    #[arg(long)]
    pub(super) requests: Option<u64>,
    /// 普通矩阵项的预热请求数
    #[arg(long)]
    pub(super) warmup: Option<u32>,
    /// 普通矩阵项的并发客户端数
    #[arg(long)]
    pub(super) concurrency: Option<u32>,
    /// 持续更新期间的发包秒数
    #[arg(long, default_value_t=10, value_parser=clap::value_parser!(u64).range(2..=86400))]
    update_seconds: u64,
}

#[derive(Clone, Copy, Debug, ValueEnum, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Case {
    Baseline,
    Disabled,
    Unmatched,
    One,
    Five,
    Ten,
    TraceOne,
    TraceTen,
    Large,
    Sse100,
    Timeout,
    Reload,
}

impl Middleware {
    pub(super) fn validate(&self, p: &Plan) -> Result<()> {
        ensure!(
            p.scenarios == [Scenario::Http]
                && p.duration.is_none()
                && p.rps.is_none()
                && p.websocket_upstream != Some(true)
                && p.cancel_rate == 0.
                && p.disconnect_rate == 0.,
            "middleware 需要定量 HTTP 方案，流式、超时和更新由矩阵控制"
        );
        for (i, case) in self.cases.iter().enumerate() {
            ensure!(!self.cases[..i].contains(case), "矩阵项重复 {case:?}");
        }
        Ok(())
    }
}

impl Case {
    fn layers(self) -> usize {
        match self {
            Self::Baseline => 0,
            Self::Five => 5,
            Self::Ten | Self::TraceTen => 10,
            _ => 1,
        }
    }

    fn stage(self) -> &'static str {
        match self {
            Self::TraceOne | Self::TraceTen => "request",
            _ => "http",
        }
    }

    fn name(self, layer: usize) -> String {
        if self == Self::Unmatched {
            "miss".to_owned()
        } else if self.stage() == "request" {
            format!("trace-{layer}")
        } else {
            format!("layer-{layer}")
        }
    }

    fn plan(self, base: &Plan, seconds: u64) -> Plan {
        let mut p = base.clone();
        match self {
            Self::Sse100 => {
                p.scenarios = vec![Scenario::Sse];
                p.concurrency = 100;
                p.requests = Some(100);
                p.warmup = 0;
                p.first_token_ms = p.first_token_ms.max(1000);
            }
            Self::Large => {
                p.concurrency = p.concurrency.min(4);
                p.requests = p.requests.map(|count| count.min(16));
                p.warmup = p.warmup.min(1);
            }
            Self::Timeout => {
                p.scenarios = vec![Scenario::MiddlewareTimeout];
                p.warmup = 0;
            }
            Self::Reload => {
                p.duration = Some(seconds);
                p.requests = None;
                p.first_byte_ms = p.first_byte_ms.max(25);
            }
            _ => {}
        }
        p
    }
}

pub(super) struct Fixture<'a> {
    pub(super) case: Case,
    packages: &'a Path,
    directory: &'a Path,
}

impl Fixture<'_> {
    async fn enable(
        &self,
        admin: &Admin,
        instance: &Value,
        order: usize,
        epoch: u64,
    ) -> Result<()> {
        admin
            .update(
                instance,
                json!({
                    "directory":self.directory,"hang":self.case == Case::Timeout,"epoch":epoch
                }),
                order,
                self.case.stage(),
            )
            .await
    }

    pub(super) async fn install(&self, admin: &Admin) -> Result<()> {
        for layer in 1..=self.case.layers() {
            let archive = self
                .packages
                .join(format!("{}.tar.gz", self.case.name(layer)));
            let digest = admin.upload(&archive).await?;
            let instances = admin.instances().await?;
            let instance = instances
                .iter()
                .find(|i| i["artifactSha256"] == digest)
                .context("上传后未找到默认实例")?;
            ensure!(
                instance["enabled"] == false
                    && instance["loadError"].is_null()
                    && instance["compatibilityWarning"].is_null(),
                "默认实例或插件兼容性异常"
            );
            if self.case != Case::Disabled {
                self.enable(admin, instance, layer, 0).await?;
            }
        }
        let instances = admin.instances().await?;
        let enabled = self.case != Case::Disabled;
        ensure!(
            instances.len() == self.case.layers()
                && instances.iter().all(|i| i["enabled"] == enabled
                    && i["running"] == enabled
                    && (!enabled || i["runtime"]["actualRevision"] == i["revision"])),
            "中间件实例状态与矩阵项不符"
        );
        Ok(())
    }
}

pub(super) async fn run(
    args: &Middleware,
    binary: &Path,
    base: &Plan,
    work: &Path,
) -> Result<Value> {
    let cases = if args.cases.is_empty() {
        Case::value_variants()
    } else {
        &args.cases
    };
    package::prepare(cases, work).await?;
    let mut rows = Vec::new();
    for &case in cases {
        eprintln!("中间件矩阵 · {case:?}");
        let plan = case.plan(base, args.update_seconds);
        let directory = work.join(format!("{case:?}"));
        fs::create_dir(&directory)?;
        let fixture = Fixture {
            case,
            packages: work,
            directory: &directory,
        };
        // SSE 与定量 HTTP 的分布不同，必须用相同发包方案独立测量首 Token 基线
        let baseline = if case == Case::Sse100 {
            let reference = request::execute(binary, &plan, None, None).await?;
            let first = &reference["results"][0];
            ensure!(
                reference["passed"] == true && first["upstream"]["peak_active"] == 100,
                "无插件 SSE 对照未达到 100 路并发或校验失败"
            );
            Some(
                first["first_token_p95_ms"]
                    .as_f64()
                    .context("缺少对照首 Token 耗时")?,
            )
        } else {
            None
        };
        let mut batch = request::execute(binary, &plan, None, Some(&fixture)).await?;
        let mut row = batch["results"]
            .as_array_mut()
            .and_then(Vec::pop)
            .unwrap_or_else(|| json!({}));
        if let Some(baseline) = baseline {
            row["first_token_baseline_p95_ms"] = json!(baseline);
            row["first_token_delta_p95_ms"] = json!(
                row["first_token_p95_ms"]
                    .as_f64()
                    .map(|current| current - baseline)
            );
        }
        row["dataset"] = json!(case);
        row["scenario"] = json!(plan.scenarios[0]);
        row["passed"] = batch["passed"].take();
        row["resources"] = batch["resources"].take();
        row["totals"] = batch["totals"].take();
        row["warmups"] = batch["warmups"].take();
        rows.push(row);
    }
    Ok(json!({"passed":rows.iter().all(|r| r["passed"]==true),"results":rows}))
}
