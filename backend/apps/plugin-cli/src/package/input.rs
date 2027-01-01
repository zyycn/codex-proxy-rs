//! 校验作者清单与项目内资源，冻结打包所用的文件内容和摘要

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read as _},
    path::{Component, Path, PathBuf},
};

use gateway_plugin_sdk::{
    MANIFEST_VERSION, Manifest, PROTOCOL_VERSION, Package, valid_package_path,
};
use sha2::{Digest as _, Sha256};

use super::{invalid_manifest, io_failure, package_limit, target};
use crate::{Failure, MAXIMUM_EXPANDED_BYTES, MAXIMUM_MANIFEST_BYTES};

pub(super) struct Prepared {
    pub manifest: Manifest,
    pub encoded: Vec<u8>,
    pub files: BTreeMap<String, Vec<u8>>,
}

pub(super) fn author(path: &Path) -> Result<Manifest, Failure> {
    let bytes = read_regular_file(path, MAXIMUM_MANIFEST_BYTES)?;
    let manifest = Manifest::from_author_slice(&bytes).map_err(|_| diagnose(path, &bytes))?;
    // 作者清单可被 SDK 解析，生成平台包时则明确要求有界的宿主版本
    if manifest.engines.codex_proxy_rs.comparators.is_empty() {
        return Err(invalid_manifest(path)
            .pointer("/engines/codex-proxy-rs")
            .hint("请填写支持的宿主版本范围，安装包不接受全版本通配"));
    }
    Ok(manifest)
}

// 只在失败路径补充可定位的字段，不转发可能带有敏感值的反序列化错误
fn diagnose(path: &Path, bytes: &[u8]) -> Failure {
    let issue = invalid_manifest(path);
    let manifest = match Manifest::from_json_slice(bytes) {
        Ok(manifest) => manifest,
        Err(err) if err.line() > 0 => {
            return issue.hint(format!(
                "检查第 {} 行第 {} 列附近的 JSON 和重复字段",
                err.line(),
                err.column()
            ));
        }
        Err(_) => return issue,
    };
    if manifest.package.is_some() {
        return issue
            .pointer("/package")
            .hint("请使用作者清单，移除由打包命令生成的 package 字段");
    }
    if manifest.manifest_version != MANIFEST_VERSION {
        return issue
            .pointer("/manifestVersion")
            .hint(format!("当前 SDK 支持清单版本 {MANIFEST_VERSION}"));
    }
    for (capability, declaration) in manifest.contributes {
        let versions = capability.contract_versions();
        if !versions.contains(&declaration.version) {
            return issue
                .pointer(format!("/contributes/{}/version", capability.identifier()))
                .hint(format!(
                    "核对目标宿主与处理器合同，当前 SDK 支持版本 {versions:?}"
                ));
        }
        if !capability.accepts_stages(&declaration.stages)
            && (!declaration.stages.is_empty() || capability.fixed_stages().is_empty())
        {
            return issue
                .pointer(format!("/contributes/{}/stages", capability.identifier()))
                .hint(format!(
                    "核对能力所需阶段，可选阶段为 {}",
                    serde_json::json!(capability.allowed_stages())
                ));
        }
    }
    issue
}

fn parse_resource_maps(values: &[String]) -> Result<BTreeMap<String, PathBuf>, Failure> {
    let mut resource_maps = BTreeMap::new();
    for value in values {
        let (prefix, directory) = value.split_once('=').ok_or_else(|| {
            Failure::new(
                "invalid_mapping",
                "--resource-map must use package-prefix=source-directory",
            )
        })?;
        if !valid_package_path(prefix) || prefix.contains('/') {
            return Err(Failure::new(
                "invalid_mapping",
                "invalid resource-map package prefix",
            ));
        }
        let directory = PathBuf::from(directory);
        if directory.as_os_str().is_empty()
            || !directory
                .components()
                .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
        {
            return Err(Failure::new(
                "invalid_mapping",
                "resource-map source directory must be a non-empty project-relative path",
            ));
        }
        if resource_maps.insert(prefix.to_owned(), directory).is_some() {
            return Err(Failure::new(
                "invalid_mapping",
                format!("duplicate resource-map package prefix {prefix}"),
            ));
        }
    }
    Ok(resource_maps)
}

pub(super) fn prepare(
    path: &Path,
    binary: PathBuf,
    triple: &str,
    mappings: &[String],
) -> Result<Prepared, Failure> {
    let target = target(triple)?;
    let mappings = parse_resource_maps(mappings)?;
    let mut manifest = author(path)?;
    let project = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let root = fs::canonicalize(project).map_err(|err| io_failure(project, err))?;
    let mut sources = BTreeMap::from([(manifest.main.clone(), binary)]);
    let mut used = BTreeSet::new();
    for key in manifest.resources.keys() {
        let (prefix, remainder) = key
            .split_once('/')
            .map_or((key.as_str(), None), |(p, r)| (p, Some(r)));
        let source = if let Some(directory) = mappings.get(prefix) {
            used.insert(prefix);
            project.join(directory).join(remainder.ok_or_else(|| {
                Failure::new(
                    "invalid_mapping",
                    format!("mapped resource {key} must have a path below prefix {prefix}"),
                )
            })?)
        } else {
            project.join(key)
        };
        let resource = fs::canonicalize(&source).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                Failure::new("resource_missing", "找不到声明的页面或插件资源")
                    .file(path)
                    .pointer(format!("/resources/{}", key.replace('/', "~1")))
                    .hint("检查资源路径、前端构建输出与 --resource-map 映射")
            } else {
                io_failure(&source, err)
            }
        })?;
        if !resource.starts_with(&root) {
            return Err(Failure::new(
                "resource_outside_project",
                "resource source escapes the plugin project",
            )
            .file(&source));
        }
        sources.insert(key.clone(), source);
    }
    if let Some(prefix) = mappings
        .keys()
        .find(|prefix| !used.contains(prefix.as_str()))
    {
        return Err(Failure::new(
            "invalid_mapping",
            format!("unused resource-map package prefix: {prefix}"),
        ));
    }

    let mut files = BTreeMap::new();
    let mut digests = BTreeMap::new();
    let mut remaining = MAXIMUM_EXPANDED_BYTES;
    for (key, source) in sources {
        let bytes = read_regular_file(&source, remaining)?;
        remaining -= bytes.len() as u64;
        digests.insert(key.clone(), hex::encode(Sha256::digest(&bytes)));
        files.insert(key, bytes);
    }
    manifest.package = Some(Package {
        protocol_version: PROTOCOL_VERSION,
        target,
        files: digests,
    });
    manifest.validate().map_err(|_| invalid_manifest(path))?;
    let mut encoded = serde_json::to_vec_pretty(&manifest).map_err(|_| invalid_manifest(path))?;
    encoded.push(b'\n');
    if encoded.len() as u64 > MAXIMUM_MANIFEST_BYTES {
        return Err(package_limit().file(path));
    }
    Ok(Prepared {
        manifest,
        encoded,
        files,
    })
}

pub(crate) fn read_regular_file(path: &Path, maximum: u64) -> Result<Vec<u8>, Failure> {
    let metadata = fs::symlink_metadata(path).map_err(|err| io_failure(path, err))?;
    if !metadata.file_type().is_file() {
        return Err(Failure::new(
            "invalid_input_file",
            "package input must be a regular non-symlink file",
        )
        .file(path));
    }
    if metadata.len() > maximum {
        return Err(package_limit().file(path));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or_default());
    File::open(path)
        .and_then(|file| file.take(maximum.saturating_add(1)).read_to_end(&mut bytes))
        .map_err(|err| io_failure(path, err))?;
    if bytes.len() as u64 > maximum {
        return Err(package_limit().file(path));
    }
    Ok(bytes)
}
