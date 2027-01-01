//! 用仓内 CLI 和同一份 SDK 程序打包不同身份，构建不计入测量

use std::{collections::BTreeSet, fs, path::Path, process::Stdio};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::process::Command;

use super::{super::build, Case};

pub(super) async fn prepare(cases: &[Case], work: &Path) -> Result<()> {
    let names: BTreeSet<_> = cases
        .iter()
        .flat_map(|case| (1..=case.layers()).map(|n| case.name(n)))
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    let mut cargo = build::cargo(build::benchmarks(), "build");
    cargo.args([
        "--release",
        "--example",
        "middleware",
        "--message-format=json-render-diagnostics",
    ]);
    let binary = build::executable(cargo, "middleware").await?;
    let mut cargo = build::cargo(&build::root().join("backend"), "build");
    cargo.args([
        "--release",
        "--bin",
        "cpr-plugin",
        "--message-format=json-render-diagnostics",
    ]);
    let cli = build::executable(cargo, "cpr-plugin").await?;
    let rustc = Command::new("rustc")
        .args(["+1.99.1", "-vV"])
        .output()
        .await?;
    let version = String::from_utf8(rustc.stdout)?;
    let target = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .context("缺少宿主平台")?;
    let manifest = work.join("plugin.json");
    for name in names {
        let author = Command::new(&binary)
            .arg(&name)
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(author.status.success(), "清单生成失败 {name}");
        fs::write(&manifest, author.stdout)?;
        let result = Command::new(&cli)
            .kill_on_drop(true)
            .args(["package", "--json", "--manifest"])
            .arg(&manifest)
            .arg("--binary")
            .arg(&binary)
            .args(["--target", target, "--output-dir"])
            .arg(work)
            .stderr(Stdio::inherit())
            .output()
            .await?;
        let report: Value = serde_json::from_slice(&result.stdout)?;
        ensure!(
            result.status.success() && report["ok"] == true,
            "打包失败 {name} {}",
            report["diagnostics"]
        );
        let archive = report["artifacts"]
            .as_array()
            .context("缺少打包产物")?
            .iter()
            .find(|a| a["kind"] == "archive")
            .and_then(|a| a["path"].as_str())
            .context("缺少插件归档")?;
        fs::rename(archive, work.join(format!("{name}.tar.gz")))?;
    }
    Ok(())
}
