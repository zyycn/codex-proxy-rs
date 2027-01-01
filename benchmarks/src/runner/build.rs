//! 两个提交用同一工具链和构建参数。只检出构建所需源码，不切换分支。

use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

fn root() -> &'static Path {
    benchmarks().parent().expect("基准工作区须位于仓库根目录下")
}

pub(super) fn benchmarks() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

pub(super) fn cargo(workspace: &Path, operation: &str) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(workspace)
        .kill_on_drop(true)
        .args(["+1.99.1", operation, "--locked"]);
    cmd
}

async fn git(args: &[&str]) -> Result<String> {
    let result = Command::new("git")
        .current_dir(root())
        .args(args)
        .kill_on_drop(true)
        .output()
        .await?;
    ensure!(result.status.success(), "无法解析本地 Git 版本");
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

pub(super) async fn backend_revision() -> Result<String> {
    revision(&["backend", "release/version.yaml"]).await
}

pub(super) async fn revision(paths: &[&str]) -> Result<String> {
    let head = git(&["rev-parse", "HEAD"]).await?;
    let mut status = vec!["status", "--porcelain", "--"];
    status.extend_from_slice(paths);
    let dirty = !git(&status).await?.is_empty();
    Ok(if dirty { format!("{head}+dirty") } else { head })
}

pub(super) async fn gateway(work: &Path, reference: &str, slot: &str) -> Result<(String, PathBuf)> {
    let tree = work.join(slot);
    let (name, checkout) = if reference == "WORKTREE" {
        (
            revision(&["backend", "release/version.yaml"]).await?,
            root(),
        )
    } else {
        let sha = git(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ])
        .await?;
        fs::create_dir(&tree)?;
        let archive = tree.join("snapshot.tar");
        let status = Command::new("git")
            .current_dir(root())
            .kill_on_drop(true)
            .args(["archive", "--format=tar", "--output"])
            .arg(&archive)
            .args([&sha, "backend", "release/version.yaml"])
            .status()
            .await?;
        ensure!(
            status.success(),
            "请使用本地具有 backend 与 release/version.yaml 的受信任版本"
        );
        ensure!(
            Command::new("tar")
                .kill_on_drop(true)
                .arg("-xf")
                .arg(&archive)
                .arg("-C")
                .arg(&tree)
                .status()
                .await?
                .success(),
            "解包失败"
        );
        (sha, tree.as_path())
    };
    let mut cargo = cargo(&checkout.join("backend"), "build");
    cargo.args([
        "--release",
        "--bin",
        "codex-proxy-rs",
        "--message-format=json-render-diagnostics",
    ]);
    if reference != "WORKTREE" {
        cargo.env("CARGO_TARGET_DIR", tree.join("target"));
    }
    let result = cargo.stderr(Stdio::inherit()).output().await?;
    ensure!(result.status.success(), "网关构建失败 {name}");
    let binary = result
        .stdout
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .filter(|v| v["target"]["name"] == "codex-proxy-rs")
        .find_map(|v| v["executable"].as_str().map(PathBuf::from))
        .context("没有网关构建产物")?;
    let target = work.join(format!("gateway-{slot}"));
    fs::copy(binary, &target)?;
    Ok((name, target))
}
