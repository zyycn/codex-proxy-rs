//! 插件开发命令行的参数、归档校验与输出行为测试

mod package;
mod project;
mod publish;

use std::process::{Command, Output};

fn cli(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cpr-plugin"))
        .args(arguments)
        .output()
        .unwrap()
}

fn assert_rejected(arguments: &[&str], message: &str) {
    let output = cli(arguments);
    assert!(
        !output.status.success(),
        "{arguments:?} unexpectedly succeeded"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(message),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn root_help_lists_author_commands() {
    let output = cli(&["--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("cpr-plugin [OPTIONS] <COMMAND>"), "{help}");
    for command in ["check", "test", "dev", "package", "publish"] {
        assert!(help.contains(command), "{help}");
    }
}

#[test]
fn version_uses_the_user_command_name() {
    let output = cli(&["--version"]);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("cpr-plugin {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn package_help_does_not_require_inputs() {
    let output = cli(&["package", "--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("cpr-plugin package"), "{help}");
    assert!(help.contains("--resource-map"), "{help}");
}

#[test]
fn command_errors_identify_missing_or_unknown_arguments() {
    assert_rejected(&[], "Usage: cpr-plugin");
    assert_rejected(&["unknown"], "unrecognized subcommand");
    assert_rejected(&["package"], "--manifest");
}

fn source_manifest() -> &'static [u8] {
    br#"{
      "manifestVersion":2,
      "name":"request-workbench",
      "displayName":"Request Workbench",
      "publisher":"codex-proxy",
      "version":"0.1.0",
      "description":"test package",
      "license":"Apache-2.0",
      "engines":{"codex-proxy-rs":">=3.12.0, <4.0.0"},
      "main":"bin/plugin",
      "runtime":"trustedProcess",
      "contributes":{
        "provider":{},
        "middleware":{"version":7,"stages":["request","http"],"httpPaths":["/v1/compress/*"],"inputFormats":["openai","http"],"outputFormats":["openai","http"]},
        "management":{"version":2}
      },
      "icon":{"light":"assets/icon.png","dark":"assets/icon.svg"},
      "resources":{"LICENSE":"text/plain","assets/icon.png":"image/png","assets/icon.svg":"image/svg+xml","web/index.html":"text/html","web/app.js":"text/javascript","web/app.css":"text/css"}
    }"#
}

#[test]
fn json_handles_argument_errors_without_echoing_user_input() {
    for (args, command) in [
        (vec!["--json", "unknown"], None),
        (
            vec!["dev", "--input", "private-text", "--unknown", "--json"],
            Some("dev"),
        ),
        (
            vec!["--json", "check", "--target", "private-text"],
            Some("check"),
        ),
        (
            vec!["check", "--binary", "private-text", "--json"],
            Some("check"),
        ),
        (
            vec!["check", "--resource-map", "web=dist", "--json"],
            Some("check"),
        ),
    ] {
        let output = cli(&args);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stderr.is_empty());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("private-text"));
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["schema_version"], 1);
        assert_eq!(result["command"].as_str(), command);
        assert_eq!(result["diagnostics"][0]["code"], "invalid_arguments");
    }
    let help = cli(&["--json", "check", "--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: cpr-plugin check"));
}
