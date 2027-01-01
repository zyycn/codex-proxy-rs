//! 静态检查的范围、失败诊断与打包输入边界

use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::source_manifest;

fn project() -> TempDir {
    let root = tempfile::tempdir().unwrap();
    let mut manifest: Value = serde_json::from_slice(source_manifest()).unwrap();
    manifest.as_object_mut().unwrap().remove("icon");
    manifest["resources"] = json!({"web/index.html":"text/html"});
    manifest["description"] = json!("private-text");
    fs::write(root.path().join("plugin.json"), manifest.to_string()).unwrap();
    root
}

fn run(root: &Path, args: &[&str], code: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_cpr-plugin"))
        .current_dir(root)
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private-text"));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["ok"], code == 0);
    result
}

fn with_inputs(root: &Path, action: &str, code: i32) -> Value {
    let mut args = vec![
        action,
        "--manifest",
        "plugin.json",
        "--target",
        "aarch64-apple-darwin",
        "--binary",
        "plugin",
        "--resource-map",
        "web=dist",
    ];
    if action == "package" {
        args.extend(["--output-dir", "output"]);
    }
    run(root, &args, code)
}

#[test]
fn manifest_only_normalizes_shorthand_without_requiring_build_outputs() {
    let dir = project();
    let root = dir.path();
    let report = run(root, &["check"], 0);
    let data = &report["data"];
    assert_eq!(data["plugin_id"], "codex-proxy.request-workbench");
    assert_eq!(
        data["capabilities"]["provider"]["stages"],
        json!(["registration"])
    );
    assert_eq!(data["resources"], json!(["web/index.html"]));
    assert!(data["target"].is_null());
    assert!(
        report["not_checked"]
            .as_array()
            .unwrap()
            .contains(&json!("binary"))
    );
    let output = Command::new(env!("CARGO_BIN_EXE_cpr-plugin"))
        .current_dir(root)
        .arg("check")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("provider v1"));
    assert!(text.contains("web/index.html"));
    assert!(!text.contains("private-text"));
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
}

#[test]
fn missing_resource_points_to_the_manifest_and_only_packaging_writes_files() {
    let dir = project();
    let root = dir.path();
    let author = fs::read(root.join("plugin.json")).unwrap();
    fs::write(root.join("plugin"), "#!/bin/sh\ntouch ran\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join("plugin"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    for command in ["check", "package"] {
        let report = with_inputs(root, command, 1);
        let error = &report["diagnostics"][0];
        assert_eq!(error["code"], "resource_missing");
        assert_eq!(error["file"], "plugin.json");
        assert_eq!(error["pointer"], "/resources/web~1index.html");
        assert!(report["artifacts"].as_array().unwrap().is_empty());
    }
    fs::create_dir(root.join("dist")).unwrap();
    fs::write(root.join("dist/index.html"), "built").unwrap();
    let report = with_inputs(root, "check", 0);
    assert_eq!(report["data"]["target"]["architecture"], "aarch64");
    assert!(
        report["not_checked"]
            .as_array()
            .unwrap()
            .contains(&json!("binary_architecture"))
    );
    assert!(!root.join("output").exists());
    let built = with_inputs(root, "package", 0);
    assert_eq!(built["data"], report["data"]);
    let archive = &built["artifacts"][0];
    assert_eq!(archive["kind"], "archive");
    let path = root.join(archive["path"].as_str().unwrap());
    let bytes = fs::read(&path).unwrap();
    assert_eq!(with_inputs(root, "package", 0), built);
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert_eq!(fs::read(root.join("plugin.json")).unwrap(), author);
    assert!(!root.join("ran").exists());
}

#[test]
fn incompatible_capabilities_and_duplicate_fields_are_rejected_without_raw_values() {
    let dir = project();
    let root = dir.path();
    let path = root.join("plugin.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["contributes"]["provider"]["version"] = json!(77);
    fs::write(&path, manifest.to_string()).unwrap();
    let error = &run(root, &["check"], 1)["diagnostics"][0];
    assert_eq!(error["code"], "invalid_manifest");
    assert_eq!(error["pointer"], "/contributes/provider/version");
    fs::write(&path, br#"{"private-text":1,"private-text":2}"#).unwrap();
    assert_eq!(
        run(root, &["check"], 1)["diagnostics"][0]["code"],
        "invalid_manifest"
    );
    fs::File::create(&path).unwrap().set_len(65537).unwrap();
    assert_eq!(
        run(root, &["check"], 1)["diagnostics"][0]["code"],
        "size_limit"
    );
}

#[cfg(unix)]
#[test]
fn mapped_directory_cannot_escape_the_project() {
    let dir = project();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("index.html"), "private-text").unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("dist")).unwrap();
    for action in ["check", "package"] {
        let value = with_inputs(dir.path(), action, 1);
        assert_eq!(value["diagnostics"][0]["code"], "resource_outside_project");
    }
}
