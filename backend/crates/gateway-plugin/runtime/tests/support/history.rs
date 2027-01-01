//! 在隔离目录中使用本地正式版标签的 SDK、CLI 和锁文件构建历史制品

use std::{fs, path::Path, process::Command, sync::Arc};

use serde_json::json;

pub struct Release {
    pub version: &'static str,
    pub commit: &'static str,
}

impl Release {
    pub fn extract(&self, destination: &Path) {
        // 构建会执行标签里的代码，不能只信任可移动的标签名
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.."))
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "需要本地正式版标签 v{} 及完整源码：{}",
                self.version,
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        };
        let tag = format!("refs/tags/v{}^{{commit}}", self.version);
        let resolved = git(&["rev-parse", "--verify", &tag]);
        assert_eq!(resolved.trim_ascii(), self.commit.as_bytes(), "{tag}");
        let source = git(&[
            "archive",
            "--format=tar",
            &format!("{}:backend", self.commit),
        ]);
        tar::Archive::new(source.as_slice())
            .unpack(destination)
            .unwrap();
        let examples = destination.join("crates/gateway-plugin/sdk/examples");
        fs::create_dir_all(&examples).unwrap();
        // 夹具使用旧版调度合同，只能作为历史 SDK 的编译输入
        fs::write(
            examples.join("history.rs"),
            include_str!("history-worker.rs.in"),
        )
        .unwrap();
    }

    pub fn package(&self, source: &Path, target: &Path, scheduler: bool) -> (Arc<[u8]>, String) {
        let mut manifest = json!({
            "manifestVersion": 2,
            "publisher": "test",
            "name": "history",
            "displayName": "History",
            "description": "历史制品回归",
            "license": "MIT",
            "version": self.version,
            "engines": {"codex-proxy-rs": ">=1.0.0"},
            "main": "bin/history",
            "runtime": "trustedProcess",
            "contributes": {"management": {"version": 2}},
        });
        if scheduler {
            manifest["contributes"]["scheduler"] = json!({"version": 4});
        }
        let path = source.join("crates/gateway-plugin/sdk/examples/plugin.json");
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();

        // 共用依赖缓存，CLI 和测试插件始终从同一标签、同一份锁构建
        let status = Command::new("cargo")
            .current_dir(source)
            .args([
                "build",
                "--frozen",
                "-j",
                "3",
                "-p",
                "codex-proxy-plugin-cli",
                "--bin",
                "cpr-plugin",
                "-p",
                "gateway-plugin-sdk",
                "--example",
                "history",
                "--features",
                "gateway-plugin-sdk/io,tokio/io-std",
            ])
            .env("CARGO_PROFILE_DEV_DEBUG", "0")
            .env("CARGO_TARGET_DIR", target)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "v{} 离线构建失败，请检查 Cargo 缓存",
            self.version
        );

        let host = Command::new("rustc")
            .args(["--print", "host-tuple"])
            .output()
            .unwrap();
        assert!(host.status.success());
        let triple = std::str::from_utf8(&host.stdout).unwrap().trim();
        let output = source.join(if scheduler { "scheduler" } else { "management" });
        let status = Command::new(target.join("debug/cpr-plugin"))
            .current_dir(source)
            .args(["package", "--manifest"])
            .arg(path)
            .arg("--binary")
            .arg(target.join("debug/examples/history"))
            .args(["--target", triple, "--output-dir"])
            .arg(&output)
            .status()
            .unwrap();
        assert!(status.success(), "v{} 打包失败", self.version);
        let name = format!("test.history-{}-{triple}.tar.gz", self.version);
        let checksum = fs::read_to_string(output.join(format!("{name}.sha256"))).unwrap();
        let digest = checksum.split_whitespace().next().unwrap().to_owned();
        (fs::read(output.join(name)).unwrap().into(), digest)
    }
}
