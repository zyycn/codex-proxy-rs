//! 从真实命令入口检查运行边界，参数错误不应启动网关或拉起容器。

mod config;

use std::{fs, process::Command};

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cpr-bench"));
    command.env("TOKIO_WORKER_THREADS", "1");
    command
}

fn rejects(command: &mut Command, expected: &str) {
    let response = command.output().unwrap();
    assert!(!response.status.success());
    let error = String::from_utf8(response.stderr).unwrap();
    assert!(error.contains(expected), "{error}");
}

#[test]
fn existing_output_directory_is_never_reused() {
    let work = tempfile::tempdir().unwrap();
    let previous = work.path().join("report.json");
    fs::write(&previous, b"original").unwrap();
    rejects(
        cli().args(["quick", "--output"]).arg(work.path()),
        "请使用新报告目录",
    );
    assert_eq!(fs::read(previous).unwrap(), b"original");
}

#[test]
fn comparison_requires_two_source_builds() {
    rejects(
        cli().args(["compare", "--base", "HEAD", "--gateway-bin", "unused"]),
        "版本比较需要构建两个版本",
    );
}
