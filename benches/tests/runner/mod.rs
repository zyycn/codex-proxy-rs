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

#[test]
#[ignore = "需要 Docker 和本机 release 构建，显式运行完整网关矩阵"]
fn middleware_matrix_checks_real_gateway_calls_and_reclamation() {
    let work = tempfile::tempdir().unwrap();
    let output = work.path().join("report");
    let status = cli()
        .args([
            "middleware",
            "--requests",
            "4",
            "--warmup",
            "1",
            "--update-seconds",
            "3",
            "--output",
        ])
        .arg(&output)
        .status()
        .unwrap();
    let data: serde_json::Value =
        serde_json::from_slice(&fs::read(output.join("report.json")).unwrap()).unwrap();
    assert!(status.success());
    let rows = data["request"]["results"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    let case = |name: &str| rows.iter().find(|r| r["dataset"] == name).unwrap();
    for (name, count) in [
        ("baseline", 0),
        ("disabled", 0),
        ("unmatched", 0),
        ("one", 4),
        ("five", 20),
        ("ten", 40),
        ("trace-one", 4),
        ("trace-ten", 40),
    ] {
        assert_eq!(case(name)["middleware"]["calls"], count);
        assert_eq!(case(name)["totals"]["requests"], 5);
    }
    for case_name in ["baseline", "trace-one", "trace-ten"] {
        let totals = &case(case_name)["totals"];
        let storage = &totals["storage_bytes"];
        assert!(totals["trace_bytes"].as_u64().unwrap() > 0);
        assert!(storage["trace_per_request"].as_u64().unwrap() > 0);
        let total = storage["model_requests"].as_u64().unwrap();
        let indexes = storage["indexes"].as_u64().unwrap();
        let toast = storage["toast"].as_u64().unwrap();
        assert!(indexes > 0 && total >= indexes + toast);
    }
    assert_eq!(case("large")["fixture"]["large_input"], true);
    assert_eq!(case("sse100")["upstream"]["peak_active"], 100);
    assert!(case("sse100")["first_frame_p95_ms"].is_number());
    assert!(case("sse100")["first_token_delta_p95_ms"].is_number());
    assert!(
        case("one")["middleware"]["handler_allocations_per_request"]
            .as_f64()
            .unwrap()
            > 0.
    );
    assert_eq!(case("timeout")["middleware"]["cancelled"], 4);
    assert_eq!(case("timeout")["totals"]["requests"], 0);
    assert!(case("reload")["middleware"]["updates"].as_u64().unwrap() >= 2);
    assert!(rows.iter().all(|row| row["middleware"]["drained"] == true));
}
