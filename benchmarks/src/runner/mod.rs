//! 编排各层测量。基准工具只经进程、管理 API 和数据面访问被测网关。

mod build;
mod config;
mod middleware;
mod request;
pub(crate) use middleware::Middleware;

use crate::{Command, environment::Container, reports};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Stdio};

use config::Plan;
pub(crate) use config::{Compare, Core, Database, Quick, Request, StdioBench};

async fn measure(target: &str, p: &Plan) -> Result<Value> {
    let mut cargo = build::cargo(build::benchmarks(), "bench");
    cargo.args(["--bench", target, "--"]);
    let _pg = if target == "database" {
        let pg = Container::postgres().await?;
        cargo
            .env("CPR_BENCH_DATABASE_URL", pg.database_url())
            .arg(p.rows.to_string())
            .arg(&p.dataset)
            .arg(p.iterations.to_string());
        Some(pg)
    } else {
        cargo.arg("--iterations").arg(p.iterations.to_string());
        if target == "stdio" {
            cargo.arg("--concurrency").arg(p.concurrency.to_string());
        } else {
            cargo.arg("--size").arg(&p.size);
        }
        None
    };
    let result = cargo.stderr(Stdio::inherit()).output().await?;
    ensure!(result.status.success(), "{target} 测量失败");
    let value: Value = serde_json::from_slice(&result.stdout).context("基准未输出 JSON")?;
    ensure!(
        value["results"].as_array().is_some_and(|v| !v.is_empty()),
        "缺少实际测量"
    );
    Ok(value)
}

async fn compare(c: &Compare, plan: &Plan, work: &Path) -> Result<Value> {
    let a = build::gateway(work, &c.base, "base").await?;
    let b = build::gateway(work, &c.head, "head").await?;
    let mut rounds = Vec::new();
    for index in 0..c.rounds {
        let mut pair = json!({});
        let mut order = [("base", &a), ("head", &b)];
        if index % 2 != 0 {
            order.reverse();
        }
        for (label, (sha, bin)) in order {
            eprintln!("第 {} 轮 · {label} · {sha}", index + 1);
            pair[label] = request::run(bin, plan, &c.request.setup).await?;
        }
        let ok = pair["base"]["passed"] == true && pair["head"]["passed"] == true;
        rounds.push(pair);
        if !ok {
            return Ok(json!({"passed":false,"base":a.0,"head":b.0,"rounds":rounds}));
        }
    }
    let changes = reports::changes(&rounds, &plan.scenarios);
    Ok(json!({"passed":true,"base":a.0,"head":b.0,"rounds":rounds,"changes":changes}))
}

pub(crate) async fn run(command: Command) -> Result<()> {
    let config::Run {
        suite,
        plan,
        setup,
        output,
    } = Plan::load(&command)?;
    let path = output.cloned().unwrap_or_else(|| {
        build::benchmarks()
            .join("target/reports")
            .join(uuid::Uuid::new_v4().to_string())
    });
    ensure!(!path.exists(), "请使用新报告目录 {}", path.display());
    let mut data = json!({
        "schema":1,"suite":suite,"plan":plan,"passed":true,
        "revision":build::revision(&["benchmarks"]).await?,
        "os":std::env::consts::OS,"arch":std::env::consts::ARCH,
        "logical_cpus":std::thread::available_parallelism()?.get(),
        "rust":"1.99.1"
    });
    if matches!(
        suite,
        "quick" | "core" | "database" | "stdio" | "middleware"
    ) {
        data["backend_revision"] = json!(build::backend_revision().await?);
    }
    if matches!(suite, "quick" | "core") {
        data["core"] = measure("core", &plan).await?;
    }
    if matches!(suite, "quick" | "database") {
        data["database"] = measure("database", &plan).await?;
    }
    if suite == "stdio" {
        data["stdio"] = measure("stdio", &plan).await?;
    }
    let work = tempfile::tempdir()?;
    if let Command::Compare(c) = &command {
        data["comparison"] = compare(c, &plan, work.path()).await?;
        data["passed"] = data["comparison"]["passed"].clone();
    } else if let Some(setup) = setup {
        let (version, binary) = if let Some(path) = &setup.gateway_bin {
            ("external".to_owned(), fs::canonicalize(path)?)
        } else {
            build::gateway(work.path(), "WORKTREE", "current").await?
        };
        data["gateway"] = json!(version);
        data["request"] = if let Command::Middleware(args) = &command {
            middleware::run(args, &binary, &plan, work.path()).await?
        } else {
            request::run(&binary, &plan, setup).await?
        };
        data["passed"] = data["request"]["passed"].clone();
    }
    reports::save(&path, &data)?;
    ensure!(
        data["passed"] == true,
        "正确性校验失败，请检查报告的 problems 和 totals"
    );
    Ok(())
}
