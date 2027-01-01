//! 验证网关基础命令无需加载配置，并拒绝非法或多余参数

use std::{fs, process::Command};

#[test]
fn basic_cli_options_do_not_load_configuration_and_reject_unexpected_arguments() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("deploy")).unwrap();
    fs::write(directory.path().join("deploy/config.yaml"), "invalid: [").unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codex-proxy-rs"))
            .args(args)
            .current_dir(directory.path())
            .env_clear()
            .output()
            .unwrap()
    };
    for flag in ["--help", "-h", "help", "--version", "-V"] {
        let output = run(&[flag]);
        assert!(output.status.success(), "{flag}");
        assert!(!output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }
    for args in [
        &["migrate"][..],
        &["migrate", "--rolling"],
        &["migrate", "--check"],
        &["cluster", "check"],
        &["cluster", "recover-empty-redis"],
    ] {
        let output = run(args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("configuration document"));
    }
    for args in [
        &["unknown"][..],
        &["--help", "extra"],
        &["serve", "extra"],
        &["serve", "--role"],
        &["serve", "--role", "unknown"],
        &["serve", "--role", "gateway", "--role", "worker"],
        &["migrate", "--role", "all"],
        &["migrate", "--rolling", "extra"],
        &["migrate", "--check", "--rolling"],
        &["migrate", "--rolling", "--check"],
        &["cluster"],
        &["cluster", "recover"],
        &["cluster", "check", "extra"],
        &["cluster", "recover-empty-redis", "extra"],
    ] {
        let output = run(args);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("configuration"));
    }
}

#[test]
fn cluster_commands_only_need_store_and_timezone_but_require_an_explicit_id() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("deploy")).unwrap();
    fs::write(
        directory.path().join("deploy/config.yaml"),
        "schema_version: 1
host: {timezone: UTC}
store:
  database: {url: '', password: ''}
  redis: {url: '', password: ''}",
    )
    .unwrap();
    for action in ["check", "recover-empty-redis"] {
        let output = Command::new(env!("CARGO_BIN_EXE_codex-proxy-rs"))
            .current_dir(directory.path())
            .env_clear()
            .args(["cluster", action])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("CPR_CLUSTER_ID"));
        assert!(!stderr.contains("cluster check"));
    }
    assert!(!directory.path().join(".runtime").exists());
}

#[test]
fn role_and_deployment_must_agree_before_loading_configuration() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("deploy")).unwrap();
    fs::write(directory.path().join("deploy/config.yaml"), "invalid: [").unwrap();
    for (args, cluster) in [
        (vec![], false),
        (vec!["serve"], false),
        (vec!["serve", "--role", "all"], false),
        (vec!["serve", "--role", "gateway"], true),
        (vec!["serve", "--role", "worker"], true),
    ] {
        for has_id in [false, true] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_codex-proxy-rs"));
            command
                .current_dir(directory.path())
                .env_clear()
                .args(&args);
            if has_id {
                command.env("CPR_CLUSTER_ID", "test");
            }
            let result = command.output().unwrap();
            assert!(!result.status.success());
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(
                stderr.contains(if has_id == cluster {
                    "configuration document"
                } else {
                    "CPR_CLUSTER_ID"
                }),
                "{args:?} {stderr}"
            );
        }
    }
    let output = Command::new(env!("CARGO_BIN_EXE_codex-proxy-rs"))
        .current_dir(directory.path())
        .env_clear()
        .env("CPR_DRAIN_SECONDS", "-1")
        .arg("serve")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("CPR_DRAIN_SECONDS"));
}

#[cfg(unix)]
#[test]
fn non_utf8_command_is_not_interpreted_as_serve() {
    use std::os::unix::ffi::OsStringExt as _;

    let output = Command::new(env!("CARGO_BIN_EXE_codex-proxy-rs"))
        .arg(std::ffi::OsString::from_vec(vec![0xff]))
        .env_clear()
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("command must be UTF-8"));
}
