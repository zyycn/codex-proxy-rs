//! 归档字节、资源与摘要测试

use flate2::read::MultiGzDecoder;
use gateway_plugin_sdk::{
    Capability, MANIFEST_VERSION, Manifest, PROTOCOL_VERSION, PluginIcon, PluginIconVariants, Stage,
};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Read as _,
    process::Command,
};

use crate::source_manifest;

#[test]
fn package_maps_generated_resources_and_preserves_themed_icon_bytes_and_digests() {
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"/>"#;
    let icons = [
        ("assets/icon.png", "image/png", b"png".as_slice()),
        ("assets/icon.svg", "image/svg+xml", svg.as_slice()),
    ];
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("example");
    fs::create_dir_all(project.join("web/dist")).unwrap();
    fs::create_dir_all(project.join("assets")).unwrap();
    fs::write(project.join("plugin.json"), source_manifest()).unwrap();
    fs::write(project.join("LICENSE"), b"license").unwrap();
    for (path, _, bytes) in icons {
        fs::write(project.join(path), bytes).unwrap();
    }
    fs::write(project.join("plugin-bin"), b"binary").unwrap();
    fs::write(project.join("web/index.html"), b"source html").unwrap();
    fs::write(project.join("web/dist/index.html"), b"built html").unwrap();
    fs::write(project.join("web/dist/app.js"), b"built js").unwrap();
    fs::write(project.join("web/dist/app.css"), b"built css").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_cpr-plugin"))
        .arg("package")
        .arg("--manifest")
        .arg(project.join("plugin.json"))
        .arg("--binary")
        .arg(project.join("plugin-bin"))
        .args(["--target", "x86_64-unknown-linux-gnu"])
        .arg("--output-dir")
        .arg(project.join("dist"))
        .args(["--resource-map", "web=web/dist"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let archive_name = "codex-proxy.request-workbench-0.1.0-x86_64-unknown-linux-gnu.tar.gz";
    let archive_path = project.join("dist").join(archive_name);
    let checksum_path = project.join("dist").join(format!("{archive_name}.sha256"));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{}\n{}\n", archive_path.display(), checksum_path.display())
    );
    let archive = File::open(&archive_path).unwrap();
    let mut package = tar::Archive::new(MultiGzDecoder::new(archive));
    let mut entries = BTreeMap::new();
    for entry in package.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        entries.insert(path, bytes);
    }
    assert_eq!(
        entries.keys().map(String::as_str).collect::<Vec<_>>(),
        vec![
            "LICENSE",
            "assets/icon.png",
            "assets/icon.svg",
            "bin/plugin",
            "plugin.json",
            "web/app.css",
            "web/app.js",
            "web/index.html",
        ]
    );
    assert_eq!(entries["web/index.html"], b"built html");
    let manifest: Manifest = serde_json::from_slice(&entries["plugin.json"]).unwrap();
    assert_eq!(manifest.manifest_version, MANIFEST_VERSION);
    assert_eq!(
        manifest.contributes[&Capability::Middleware].id,
        "codex-proxy.request-workbench.middleware"
    );
    assert!(
        manifest.contributes[&Capability::Middleware]
            .http_paths
            .contains("/v1/compress/*")
    );
    assert_eq!(
        manifest.contributes[&Capability::Management].stages,
        [Stage::Management]
    );
    let provider = &manifest.contributes[&Capability::Provider];
    assert_eq!(provider.version, 1);
    assert_eq!(provider.stages, [Stage::Registration]);
    assert_eq!(provider.id, "codex-proxy.request-workbench.provider");
    assert_eq!(
        manifest.icon,
        Some(PluginIcon::Themed(PluginIconVariants {
            light: "assets/icon.png".into(),
            dark: "assets/icon.svg".into(),
        }))
    );
    let package = manifest.package.unwrap();
    for (path, mime, bytes) in icons {
        assert_eq!(manifest.resources[path], mime);
        assert_eq!(entries[path], bytes);
        assert_eq!(package.files[path], hex::encode(Sha256::digest(bytes)));
    }
    assert_eq!(package.protocol_version, PROTOCOL_VERSION);
    assert_eq!(package.target.os, "linux");
    assert_eq!(package.target.architecture, "x86_64");
    assert_eq!(package.files.len(), 7);
    let checksum = fs::read_to_string(checksum_path).unwrap();
    let digest = hex::encode(Sha256::digest(fs::read(archive_path).unwrap()));
    assert_eq!(checksum, format!("{digest}  {archive_name}\n"));
}
