//! 从基准工作区验证依赖方向，后端测试无需检出或构建基准工具。

use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn metadata(root: &Path) -> Value {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(Path::new(data["workspace_root"].as_str().unwrap()), root);
    data
}

#[test]
fn workspaces_are_independent_and_only_measurement_targets_use_backend_crates() {
    let bench = Path::new(env!("CARGO_MANIFEST_DIR"));
    let backend = bench.parent().unwrap().join("backend");
    let tool = metadata(bench);
    let app = metadata(&backend);
    assert_eq!(tool["workspace_members"].as_array().unwrap().len(), 1);
    let package = &tool["packages"][0];
    assert_eq!(package["name"], env!("CARGO_PKG_NAME"));
    for dep in package["dependencies"].as_array().unwrap() {
        if let Some(path) = dep["path"].as_str() {
            assert!(Path::new(path).starts_with(&backend));
            assert_eq!(dep["kind"], "dev", "{}", dep["name"]);
        }
    }
    for member in app["packages"].as_array().unwrap() {
        assert_ne!(member["name"], package["name"]);
        for dep in member["dependencies"].as_array().unwrap() {
            assert_ne!(dep["name"], package["name"], "{}", member["name"]);
            if let Some(path) = dep["path"].as_str() {
                assert!(!Path::new(path).starts_with(bench), "{}", member["name"]);
            }
        }
    }
}

#[test]
fn database_measurements_use_the_same_sqlx_patch_as_the_gateway() {
    // Cargo 只采纳当前工作区根清单的补丁。跨工作区的路径依赖不会继承后端补丁。
    let manifest =
        |file| toml::from_str::<toml::Value>(&fs::read_to_string(file).unwrap()).unwrap();
    let app = manifest("../backend/Cargo.toml");
    let tool = manifest("Cargo.toml");
    let patch = |m: &toml::Value| m.get("patch")?.get("crates-io")?.get("sqlx").cloned();
    assert_eq!(patch(&app), patch(&tool));
}
