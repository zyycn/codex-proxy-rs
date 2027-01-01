//! 本地核对安装包与校验文件，显式授权后创建并回读 GitHub Release

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use flate2::read::MultiGzDecoder;
use gateway_plugin_sdk::Manifest;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::{
    Failure, MAXIMUM_COMPRESSED_BYTES, MAXIMUM_EXPANDED_BYTES, MAXIMUM_MANIFEST_BYTES, Outcome,
    Report, package,
};

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("mode").required(true).args(["dry_run", "confirm"])))]
pub(crate) struct Args {
    /// GitHub.com 目标仓库
    #[arg(long, value_name = "OWNER/REPO")]
    repo: String,
    /// 已推送的标签，须为 v 加包内版本
    #[arg(long, value_name = "TAG")]
    tag: String,
    /// package 生成的安装包，旁边须有同名 .sha256 文件，多平台可重复
    #[arg(long, value_name = "FILE", required = true)]
    artifact: Vec<PathBuf>,
    /// 仅校验本地制品并列出发布计划，不调用 gh
    #[arg(long)]
    dry_run: bool,
    /// 通过 gh 创建真实 Release 并上传附件，不覆盖已有发行版
    #[arg(long)]
    confirm: bool,
}

pub(crate) fn run(args: Args) -> Outcome {
    let repo = &args.repo;
    let tag = &args.tag;
    if !valid_repo(repo) {
        return Err(Failure::new(
            "invalid_repo",
            "请用 OWNER/REPO 指定 GitHub.com 仓库",
        ));
    }
    let staging = args.confirm.then(staging_directory).transpose()?;
    let (Plugin { id, prerelease }, assets) =
        prepare(&args.artifact, tag, staging.as_ref().map(|dir| dir.path()))?;
    let mut output = format!("{repo} {tag} · {id}");
    let mut artifacts = Vec::new();
    for (name, sha256) in &assets {
        output.push_str(&format!("\n{sha256}  {name}"));
        artifacts.push(json!({"name":name, "sha256":sha256}));
    }
    let mut data = json!({
        "repo":repo, "tag":tag, "plugin_id":id, "prerelease":prerelease,
        "dry_run":args.dry_run, "published":false
    });
    let not_checked: &[_] = if let Some(dir) = &staging {
        release(dir.path(), repo, tag, prerelease, &assets)?;
        let url = format!("https://github.com/{repo}/releases/tag/{tag}");
        output.push_str(&format!("\n已发布并核对附件 {url}"));
        data["url"] = json!(url);
        data["published"] = json!(true);
        &["source_commit", "binary_architecture"]
    } else {
        output.push_str("\n仅预演，未查询远端标签或发布");
        &[
            "source_commit",
            "binary_architecture",
            "remote_tag",
            "remote_release",
        ]
    };
    Ok(Report::new(output)
        .data(data)
        .artifacts(Value::Array(artifacts))
        .not_checked(not_checked))
}

// gh 按路径重新打开文件，只交付本次验证的字节，避免构建任务替换同名产物
fn staging_directory() -> Result<tempfile::TempDir, Failure> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder
        .prefix("cpr-release-")
        .tempdir()
        .map_err(staging_error)
}

#[derive(PartialEq, Eq)]
struct Plugin {
    id: String,
    prerelease: bool,
}

fn prepare(
    paths: &[PathBuf],
    tag: &str,
    staging: Option<&Path>,
) -> Result<(Plugin, BTreeMap<String, String>), Failure> {
    let mut assets = BTreeMap::new();
    let mut identity = None;
    for path in paths {
        let archive = package::read_regular_file(path, MAXIMUM_COMPRESSED_BYTES)?;
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| invalid_name().file(path))?;
        let checksum_name = format!("{name}.sha256");
        let checksum_path = path.with_file_name(&checksum_name);
        let digest = hex::encode(Sha256::digest(&archive));
        let checksum = format!("{digest}  {name}\n");
        if package::read_regular_file(&checksum_path, checksum.len() as u64)? != checksum.as_bytes()
        {
            return Err(
                Failure::new("checksum_mismatch", "安装包摘要或文件名与校验文件不一致")
                    .file(&checksum_path),
            );
        }
        let plugin = inspect(&archive, name, tag).map_err(|err| err.file(path))?;
        if identity
            .as_ref()
            .is_some_and(|previous| previous != &plugin)
            || assets.contains_key(name)
        {
            return Err(
                Failure::new("artifact_conflict", "请为同一插件的每个平台提供一个安装包")
                    .file(path),
            );
        }
        identity = Some(plugin);
        if let Some(dir) = staging {
            fs::write(dir.join(name), archive).map_err(staging_error)?;
            fs::write(dir.join(&checksum_name), &checksum).map_err(staging_error)?;
        }
        assets.insert(name.to_owned(), digest);
        assets.insert(
            checksum_name,
            hex::encode(Sha256::digest(checksum.as_bytes())),
        );
    }
    let plugin = identity.ok_or_else(|| Failure::new("artifact_missing", "请提供安装包"))?;
    Ok((plugin, assets))
}

fn valid_repo(repo: &str) -> bool {
    repo.split_once('/').is_some_and(|(owner, name)| {
        !owner.is_empty()
            && !owner.starts_with('-')
            && !owner.ends_with('-')
            && owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !matches!(name, "" | "." | "..")
            && !name.to_ascii_lowercase().ends_with(".git")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    })
}

fn staging_error(_: io::Error) -> Failure {
    Failure::new(
        "staging_failed",
        "无法暂存待发布的制品，请检查临时目录权限和剩余空间",
    )
}

fn invalid_name() -> Failure {
    Failure::new(
        "artifact_name_mismatch",
        "请保留 package 生成的插件名、版本与目标平台文件名",
    )
}

fn invalid_archive() -> Failure {
    Failure::new("invalid_archive", "请使用 package 生成的完整安装包")
}

fn inspect(bytes: &[u8], name: &str, tag: &str) -> Result<Plugin, Failure> {
    // 约束整个展开流，包含 tar 元数据、填充和尾部，始终不解包到文件系统
    let reader = MultiGzDecoder::new(bytes).take(MAXIMUM_EXPANDED_BYTES + 1);
    let mut tar = tar::Archive::new(reader);
    let mut entries = tar.entries().map_err(|_| invalid_archive())?;
    let mut first = entries
        .next()
        .ok_or_else(invalid_archive)?
        .map_err(|_| invalid_archive())?;
    if first.path_bytes() != &b"plugin.json"[..]
        || !first.header().entry_type().is_file()
        || first.size() > MAXIMUM_MANIFEST_BYTES
    {
        return Err(invalid_archive());
    }
    let mut manifest = Vec::new();
    first
        .read_to_end(&mut manifest)
        .map_err(|_| invalid_archive())?;
    let manifest = Manifest::from_json_slice(&manifest).map_err(|_| invalid_archive())?;
    manifest.validate().map_err(|_| invalid_archive())?;
    let id = manifest.plugin_id().map_err(|_| invalid_name())?;
    if tag != format!("v{}", manifest.version) {
        return Err(Failure::new("tag_mismatch", "发布标签必须是 v 加插件版本"));
    }
    let triple = name
        .strip_prefix(&format!("{id}-{}-", manifest.version))
        .and_then(|s| s.strip_suffix(".tar.gz"))
        .ok_or_else(invalid_name)?;
    let target = package::target(triple).map_err(|_| invalid_name())?;
    let package = manifest.package.ok_or_else(invalid_archive)?;
    if package.target != target {
        return Err(invalid_name());
    }
    let mut remaining = package.files;
    let mut buffer = [0_u8; 8192];
    for entry in entries {
        let mut entry = entry.map_err(|_| invalid_archive())?;
        if !entry.header().entry_type().is_file() || entry.size() > MAXIMUM_EXPANDED_BYTES {
            return Err(invalid_archive());
        }
        let path = entry.path_bytes();
        let name = std::str::from_utf8(&path).map_err(|_| invalid_archive())?;
        let expected = remaining.remove(name).ok_or_else(invalid_archive)?;
        let mut hash = Sha256::new();
        let mut size = 0;
        loop {
            let count = entry.read(&mut buffer).map_err(|_| invalid_archive())?;
            if count == 0 {
                break;
            }
            size += count as u64;
            hash.update(&buffer[..count]);
        }
        if size != entry.size() || hex::encode(hash.finalize()) != expected {
            return Err(Failure::new(
                "file_digest_mismatch",
                "安装包内文件与清单摘要不一致",
            ));
        }
    }
    // tar 已消费第一个结束块，核对第二个全零块并读到 gzip 末尾，拒绝截断和拼接
    let mut stream = tar.into_inner();
    let mut end = [0_u8; 512];
    stream.read_exact(&mut end).map_err(|_| invalid_archive())?;
    if !remaining.is_empty()
        || end != [0; 512]
        || stream.read(&mut buffer).map_err(|_| invalid_archive())? != 0
        || stream.limit() == 0
    {
        return Err(invalid_archive());
    }
    Ok(Plugin {
        id,
        prerelease: !manifest.version.pre.is_empty(),
    })
}

fn release(
    dir: &Path,
    repo: &str,
    tag: &str,
    prerelease: bool,
    assets: &BTreeMap<String, String>,
) -> Result<(), Failure> {
    let gh = |action: &str| {
        let mut command = Command::new("gh");
        command
            .current_dir(dir)
            .env("GH_HOST", "github.com")
            .env("GH_PROMPT_DISABLED", "1")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .args(["release", action, tag, "--repo", repo]);
        command
    };
    let mut create = gh("create");
    create.args(["--verify-tag", "--title", tag, "--notes", tag]);
    if prerelease {
        create.args(["--prerelease", "--latest=false"]);
    }
    let status = create
        .args(assets.keys())
        .stdout(Stdio::null())
        .status()
        .map_err(|_| Failure::new("gh_unavailable", "无法运行 GitHub CLI，请检查 gh 是否可用"))?;
    // 创建返回错误时也只读核实一次，绝不重发或修改已有版本
    let remote = gh("view")
        .args(["--json", "tagName,isDraft,isPrerelease,assets"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| serde_json::from_slice::<Value>(&out.stdout).ok());
    let verified = remote.is_some_and(|release| {
        release["tagName"] == tag
            && release["isDraft"] == false
            && release["isPrerelease"] == prerelease
            && release["assets"].as_array().is_some_and(|files| {
                files.len() == assets.len()
                    && assets.iter().all(|(name, hash)| {
                        files.iter().any(|file| {
                            file["name"] == *name
                                && file["state"] == "uploaded"
                                && file["digest"] == format!("sha256:{hash}")
                        })
                    })
            })
    });
    if !status.success() || !verified {
        return Err(Failure::new("release_unconfirmed", "未能确认本次发布成功")
            .hint("请先核实远端标签、发行状态与附件摘要，勿直接重试")
            .data(json!({"repo":repo, "tag":tag, "remote_matches":verified})));
    }
    Ok(())
}
