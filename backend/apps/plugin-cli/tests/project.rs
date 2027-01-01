//! 插件工程的实际 Cargo 测试计数、本地调用、监听重建与进程清理

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::{Value, json};
use tempfile::TempDir;

fn project(program: &str, tests: &str) -> TempDir {
    let root = tempfile::tempdir().unwrap();
    let backend = root.path().join("backend");
    fs::create_dir_all(backend.join("src")).unwrap();
    fs::create_dir_all(backend.join("tests")).unwrap();
    fs::write(
        backend.join("Cargo.toml"),
        r#"[package]
name = "fixture"
version = "0.1.0"
edition = "2024"
[workspace]
"#,
    )
    .unwrap();
    fs::write(
        backend.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(backend.join("src/main.rs"), program).unwrap();
    fs::write(backend.join("tests/main.rs"), tests).unwrap();
    root
}

fn command(root: &Path, action: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cpr-plugin"));
    command
        .args([action, "--json", "--project"])
        .arg(root)
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TARGET_DIR", root.join("backend/target"));
    command
}

fn report(output: Output, expected: bool) -> Value {
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private-text"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private-text"));
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.success(), expected, "{response}");
    assert_eq!(response["ok"], expected);
    response
}

#[test]
fn test_aggregates_suites_and_dev_runs_only_the_ignored_example() {
    let root = project(
        "fn main() {}\n#[test] fn unit() {}",
        r#"
#[test] fn check() {}
#[test] #[ignore] fn other() { panic!("not selected"); }
#[test] #[ignore] fn dev() {
    assert_eq!(std::env::var("CPR_PLUGIN_DEV_INPUT").unwrap(), "private-text 你好");
}
"#,
    );
    let test = report(command(root.path(), "test").output().unwrap(), true);
    assert_eq!(
        test["data"],
        json!({"passed":2,"failed":0,"ignored":2,"filtered_out":0})
    );
    let dev = report(
        command(root.path(), "dev")
            .args(["--input", "private-text 你好"])
            .output()
            .unwrap(),
        true,
    );
    assert_eq!(
        dev["data"],
        json!({"passed":1,"failed":0,"ignored":0,"filtered_out":2})
    );
}

#[test]
fn failure_does_not_relay_child_output_or_skip_later_suites() {
    let root = project(
        r#"
fn main() {}
#[test] fn failed() {
    eprintln!("private-text");
    println!("{}", "x".repeat(65536));
    panic!("private-text");
}
"#,
        "#[test] fn still_runs() {}",
    );
    let result = report(command(root.path(), "test").output().unwrap(), false);
    assert_eq!(result["diagnostics"][0]["code"], "test_failed");
    assert_eq!(result["data"]["passed"], 1);
    assert_eq!(result["data"]["failed"], 1);
}

#[test]
fn zero_executed_tests_and_missing_dev_are_not_successes() {
    let root = project("fn main() {}", "#[test] #[ignore] fn other() {}");
    for action in ["test", "dev"] {
        let result = report(command(root.path(), action).output().unwrap(), false);
        assert_eq!(result["diagnostics"][0]["code"], "no_tests");
        assert_eq!(result["data"]["passed"], 0);
    }
}

#[test]
fn invalid_dev_input_stops_before_cargo() {
    for input in [String::new(), "界".repeat(1366)] {
        let result = report(super::cli(&["dev", "--json", "--input", &input]), false);
        assert_eq!(result["diagnostics"][0]["code"], "invalid_input");
    }
}

#[cfg(unix)]
#[test]
fn watch_rebuild_and_ctrl_c_release_the_plugin_child() {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use std::{
        fs::File,
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };

    fn wait_until(mut ready: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while !ready() {
            if start.elapsed() >= Duration::from_secs(30) {
                return false;
            }
            thread::sleep(Duration::from_millis(50));
        }
        true
    }

    let tests = r#"
#[test] #[ignore] fn dev() {
    assert_eq!(std::env::var("CPR_PLUGIN_DEV_INPUT").unwrap(), "hello");
    std::process::Command::new(env!("CARGO_BIN_EXE_fixture")).arg("../first").status().unwrap();
}
"#;
    let root = project(
        r#"
fn main() {
    let path = std::env::args().nth(1).unwrap();
    let file = std::fs::File::create(path).unwrap();
    file.lock().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}
"#,
        tests,
    );
    let mut watch = command(root.path(), "dev")
        .arg("--watch")
        .env(
            "CARGO_TARGET_DIR",
            root.path().join("backend/custom-target"),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let locked = |name| File::open(root.path().join(name)).is_ok_and(|f| f.try_lock().is_err());
    let first = wait_until(|| locked("first"));
    let rebuilt = first
        && fs::write(
            root.path().join("backend/tests/main.rs"),
            tests.replace("../first", "../second"),
        )
        .is_ok()
        && wait_until(|| locked("second"));
    let released = !locked("first");
    let signal = kill(
        Pid::from_raw(watch.id().try_into().unwrap()),
        Signal::SIGINT,
    );
    if !wait_until(|| watch.try_wait().unwrap().is_some()) {
        let _ = watch.kill();
        let _ = watch.wait();
        panic!("Ctrl+C 后监听进程未退出");
    }
    let result = report(watch.wait_with_output().unwrap(), false);
    signal.unwrap();
    assert!(first, "初次调用未启动子进程");
    assert!(rebuilt, "修改源码后未启动新的子进程");
    assert!(released, "重建后原子进程未释放文件锁");
    assert_eq!(result["diagnostics"][0]["code"], "interrupted");
    assert!(wait_until(|| !locked("second")));
}
