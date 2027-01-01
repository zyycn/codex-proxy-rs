//! 只读校验与打包共享作者清单和输入准备流程

mod archive;
mod input;

use std::path::{Path, PathBuf};

use clap::Args;
use gateway_plugin_sdk::{Manifest, PROTOCOL_VERSION, PackageTarget};
use serde_json::{Value, json};

use crate::{Failure, Outcome, Report};

pub(crate) use input::read_regular_file;

#[derive(Args)]
pub(crate) struct CheckArgs {
    #[arg(
        long,
        value_name = "FILE",
        default_value = "plugin.json",
        help = "作者清单"
    )]
    manifest: PathBuf,
    #[arg(
        long,
        requires = "target",
        value_name = "FILE",
        help = "同时检查编译产物和资源"
    )]
    binary: Option<PathBuf>,
    #[arg(
        long,
        requires = "binary",
        value_name = "TRIPLE",
        help = "目标平台 triple"
    )]
    target: Option<String>,
    #[command(flatten)]
    resources: Resources,
}

#[derive(Args)]
pub(crate) struct PackageArgs {
    #[arg(long, value_name = "FILE", help = "作者清单 plugin.json")]
    manifest: PathBuf,
    #[arg(long, value_name = "FILE", help = "已编译的目标平台插件二进制")]
    binary: PathBuf,
    #[arg(long, value_name = "TRIPLE", help = "目标平台 triple")]
    target: String,
    #[arg(long, value_name = "DIRECTORY", help = "归档与 SHA-256 文件的输出目录")]
    output_dir: PathBuf,
    #[command(flatten)]
    resources: Resources,
}

#[derive(Args)]
struct Resources {
    #[arg(
        long = "resource-map",
        requires = "binary",
        value_name = "PREFIX=DIRECTORY",
        help = "包内资源前缀到项目内目录的映射，可重复传入"
    )]
    mappings: Vec<String>,
}

pub(crate) fn target(triple: &str) -> Result<PackageTarget, Failure> {
    let (os, architecture) = match triple {
        "x86_64-unknown-linux-gnu" => ("linux", "x86_64"),
        "aarch64-unknown-linux-gnu" => ("linux", "aarch64"),
        "aarch64-apple-darwin" => ("macos", "aarch64"),
        _ => return Err(
            Failure::new("unsupported_target", "unsupported plugin target").hint(
                "可选 x86_64-unknown-linux-gnu、aarch64-unknown-linux-gnu 或 aarch64-apple-darwin",
            ),
        ),
    };
    Ok(PackageTarget {
        os: os.into(),
        architecture: architecture.into(),
    })
}

fn summary(manifest: &Manifest, plugin_id: &str) -> Value {
    let capabilities = manifest
        .contributes
        .iter()
        .map(|(capability, declaration)| {
            (
                capability.identifier().to_owned(),
                json!({
                    "id": declaration.id,
                    "version": declaration.version,
                    "stages": declaration.stages,
                }),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    json!({
        "plugin_id": plugin_id,
        "version": manifest.version,
        "manifest_version": manifest.manifest_version,
        "protocol_version": PROTOCOL_VERSION,
        "engines": manifest.engines,
        "capabilities": capabilities,
        "resources": manifest.resources.keys().collect::<Vec<_>>(),
        "target": manifest.package.as_ref().map(|package| &package.target),
    })
}

pub(crate) fn check(args: CheckArgs) -> Outcome {
    let (manifest, scope, not_checked): (_, _, &'static [&'static str]) =
        if let (Some(binary), Some(triple)) = (args.binary, args.target) {
            let prepared =
                input::prepare(&args.manifest, binary, &triple, &args.resources.mappings)?;
            archive::check_size(&prepared)?;
            (
                prepared.manifest,
                "清单与打包输入",
                &["binary_architecture", "archive"],
            )
        } else {
            (
                input::author(&args.manifest)?,
                "作者清单",
                &["binary", "resources", "archive"],
            )
        };
    let id = manifest
        .plugin_id()
        .map_err(|_| invalid_manifest(&args.manifest))?;
    let mut text = format!("{id} {} {scope}通过检查", manifest.version);
    for (capability, declaration) in &manifest.contributes {
        text.push_str(&format!(
            "\n能力 {} v{}",
            capability.identifier(),
            declaration.version
        ));
    }
    for path in manifest.resources.keys() {
        text.push_str(&format!("\n资源 {path}"));
    }
    text.push_str("\n仅完成本地静态校验，未启动插件或验证宿主兼容性");
    Ok(Report::new(text)
        .data(summary(&manifest, &id))
        .not_checked(not_checked))
}

pub(crate) fn run(args: PackageArgs) -> Outcome {
    let prepared = input::prepare(
        &args.manifest,
        args.binary,
        &args.target,
        &args.resources.mappings,
    )?;
    let id = prepared
        .manifest
        .plugin_id()
        .map_err(|_| invalid_manifest(&args.manifest))?;
    let name = format!("{id}-{}-{}.tar.gz", prepared.manifest.version, args.target);
    let (archive, checksum, digest) = archive::write(&args.output_dir, &name, &prepared)?;
    Ok(
        Report::new(format!("{}\n{}", archive.display(), checksum.display()))
            .data(summary(&prepared.manifest, &id))
            .artifacts(json!([
                {"kind":"archive","path":archive.to_string_lossy(),"sha256":digest},
                {"kind":"checksum","path":checksum.to_string_lossy()}
            ]))
            .not_checked(&["binary_architecture"]),
    )
}

fn invalid_manifest(path: &Path) -> Failure {
    Failure::new(
        "invalid_manifest",
        "source or generated manifest is invalid",
    )
    .file(path)
    .hint("对照 SDK 清单合同检查必填字段、扩展项、路径与版本")
}

fn package_limit() -> Failure {
    Failure::new(
        "size_limit",
        "plugin package exceeds installation size limits",
    )
    .hint("清单上限 64 KiB，压缩包上限 32 MiB，展开上限 128 MiB")
}

fn io_failure(path: &Path, source: std::io::Error) -> Failure {
    Failure::new("file_error", format!("文件操作失败，{source}")).file(path)
}
