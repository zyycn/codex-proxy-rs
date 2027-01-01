//! 用真实打包产物和隔离的 gh 替身验证预演、确认与发布后核实

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

const TARGET: &str = "aarch64-apple-darwin";

fn package(root: &Path, version: &str, target: &str) -> PathBuf {
    let mut source: Value = serde_json::from_slice(super::source_manifest()).unwrap();
    source["version"] = json!(version);
    source.as_object_mut().unwrap().remove("icon");
    source.as_object_mut().unwrap().remove("resources");
    fs::write(root.join("plugin.json"), source.to_string()).unwrap();
    fs::write(root.join("plugin-bin"), b"synthetic binary").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_cpr-plugin"))
        .current_dir(root)
        .args([
            "package",
            "--manifest",
            "plugin.json",
            "--binary",
            "plugin-bin",
            "--target",
            target,
            "--output-dir",
            "dist",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    root.join(
        String::from_utf8(result.stdout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
}

fn publish_to(root: &Path, repo: &str, tag: &str, archive: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cpr-plugin"));
    // 即使授权测试中途失败也不能命中已安装的 gh
    command
        .env_clear()
        .env("PATH", root)
        .env("TMPDIR", root)
        .env("CALLS", root.join("calls"))
        .current_dir(root)
        .args([
            "publish",
            "--json",
            "--repo",
            repo,
            "--tag",
            tag,
            "--artifact",
        ])
        .arg(archive);
    command
}

fn publish(root: &Path, tag: &str, archive: &Path) -> Command {
    publish_to(root, "acme/plugins", tag, archive)
}

fn replace_package(archive: &Path, bytes: &[u8]) {
    fs::write(archive, bytes).unwrap();
    let digest = hex::encode(Sha256::digest(bytes));
    let name = archive.file_name().unwrap().to_str().unwrap();
    fs::write(
        archive.with_extension("gz.sha256"),
        format!("{digest}  {name}\n"),
    )
    .unwrap();
}

fn result(command: &mut Command, status: i32) -> Value {
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(status), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], status == 0);
    assert_eq!(report["command"], "publish");
    report
}

#[test]
fn dry_run_checks_multiple_targets_offline_and_requires_an_explicit_mode() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mac = package(root, "0.1.0", TARGET);
    let linux = package(root, "0.1.0", "x86_64-unknown-linux-gnu");
    result(&mut publish(root, "v0.1.0", &mac), 2);
    result(
        publish(root, "v0.1.0", &mac).args(["--dry-run", "--confirm"]),
        2,
    );
    let report = result(
        publish(root, "v0.1.0", &mac)
            .args(["--dry-run", "--artifact"])
            .arg(linux),
        0,
    );
    assert_eq!(report["artifacts"].as_array().unwrap().len(), 4);
    assert_eq!(report["data"]["plugin_id"], "codex-proxy.request-workbench");
    assert_eq!(report["data"]["published"], false);
    assert_eq!(report["data"]["prerelease"], false);
    assert!(
        report["not_checked"]
            .as_array()
            .unwrap()
            .contains(&json!("remote_tag"))
    );
    let duplicate = result(
        publish(root, "v0.1.0", &mac)
            .args(["--confirm", "--artifact"])
            .arg(&mac),
        1,
    );
    assert_eq!(duplicate["diagnostics"][0]["code"], "artifact_conflict");
    let wrong_version = result(publish(root, "v0.2.0", &mac).arg("--confirm"), 1);
    assert_eq!(wrong_version["diagnostics"][0]["code"], "tag_mismatch");
}

#[test]
fn repository_platform_and_archive_boundaries_are_checked_before_upload() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let archive = package(root, "0.1.0", TARGET);
    for repo in [
        "github.com/acme/plugins",
        "acme/..",
        "acme/plugins.git",
        "plugins",
    ] {
        let error = result(
            publish_to(root, repo, "v0.1.0", &archive).arg("--confirm"),
            1,
        );
        assert_eq!(error["diagnostics"][0]["code"], "invalid_repo");
    }
    let bytes = fs::read(&archive).unwrap();
    let renamed = root.join(
        archive
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .replace(TARGET, "aarch64-unknown-linux-gnu"),
    );
    replace_package(&renamed, &bytes);
    let error = result(publish(root, "v0.1.0", &renamed).arg("--confirm"), 1);
    assert_eq!(error["diagnostics"][0]["code"], "artifact_name_mismatch");
    for bad in [bytes.repeat(2), bytes[..bytes.len() - 1].to_vec()] {
        replace_package(&archive, &bad);
        let error = result(publish(root, "v0.1.0", &archive).arg("--confirm"), 1);
        assert_eq!(error["diagnostics"][0]["code"], "invalid_archive");
    }
}

#[test]
fn confirmation_checks_archive_and_internal_digests_before_contacting_github() {
    use std::io::{Read as _, Write as _};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let archive = package(root, "0.1.0", TARGET);
    let mut contents = Vec::new();
    MultiGzDecoder::new(fs::File::open(&archive).unwrap())
        .read_to_end(&mut contents)
        .unwrap();
    let offset = contents
        .windows(b"synthetic binary".len())
        .position(|bytes| bytes == b"synthetic binary")
        .unwrap();
    contents[offset] ^= 1;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&contents).unwrap();
    let bytes = encoder.finish().unwrap();
    fs::write(&archive, &bytes).unwrap();
    let outer = result(publish(root, "v0.1.0", &archive).arg("--confirm"), 1);
    assert_eq!(outer["diagnostics"][0]["code"], "checksum_mismatch");
    replace_package(&archive, &bytes);
    let inner = result(publish(root, "v0.1.0", &archive).arg("--confirm"), 1);
    assert_eq!(inner["diagnostics"][0]["code"], "file_digest_mismatch");
}

#[cfg(unix)]
#[test]
fn confirms_prerelease_only_after_remote_digests_match_and_never_retries_writes() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let archive = package(root, "1.0.0-rc.1", TARGET);
    let tag = "v1.0.0-rc.1";
    let gh = root.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$CALLS"
test "$GH_HOST" = github.com
test "$GH_PROMPT_DISABLED" = 1
echo "unfiltered child diagnostic" >&2
case "$2" in
    create)
        echo "unfiltered child output"
        test -s "$ARCHIVE"
        test -s "$ARCHIVE.sha256"
        exit "$CREATE_STATUS" ;;
    view) printf '%s\n' "$VIEW" ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(gh, fs::Permissions::from_mode(0o700)).unwrap();
    let assets = [archive.clone(), archive.with_extension("gz.sha256")].map(|path| {
        let hash = hex::encode(Sha256::digest(fs::read(&path).unwrap()));
        json!({"name":path.file_name().unwrap().to_str().unwrap(),"state":"uploaded","digest":format!("sha256:{hash}")})
    });
    let view = json!({"tagName":tag,"isDraft":false,"isPrerelease":true,"assets":assets});
    result(publish(root, tag, &archive).arg("--dry-run"), 0);
    assert!(!root.join("calls").exists());
    for (create, valid_digest, status) in [("0", true, 0), ("0", false, 1), ("1", true, 1)] {
        let mut remote = view.clone();
        if !valid_digest {
            remote["assets"][1]["digest"] = Value::Null;
        }
        let report = result(
            publish(root, tag, &archive)
                .env("ARCHIVE", archive.file_name().unwrap())
                .env("CREATE_STATUS", create)
                .env("VIEW", remote.to_string())
                .arg("--confirm"),
            status,
        );
        if status == 0 {
            assert_eq!(report["data"]["published"], true);
            assert_eq!(
                report["data"]["url"],
                "https://github.com/acme/plugins/releases/tag/v1.0.0-rc.1"
            );
        } else {
            assert_eq!(report["diagnostics"][0]["code"], "release_unconfirmed");
            assert_eq!(report["data"]["remote_matches"], valid_digest);
        }
        let log = fs::read_to_string(root.join("calls")).unwrap();
        let mut calls = log.lines();
        let creation = calls.next().unwrap();
        assert!(creation.starts_with("release create v1.0.0-rc.1 --repo acme/plugins "));
        assert!(creation.contains("--verify-tag"));
        assert!(creation.contains("--prerelease --latest=false"));
        assert!(creation.contains(".tar.gz.sha256"));
        assert!(!report.to_string().contains("unfiltered child"));
        assert!(
            calls
                .next()
                .unwrap()
                .starts_with("release view v1.0.0-rc.1 --repo acme/plugins ")
        );
        assert_eq!(calls.next(), None);
        fs::remove_file(root.join("calls")).unwrap();
        assert!(!fs::read_dir(root).unwrap().any(|f| {
            f.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("cpr-release-")
        }));
    }
}
