//! 从官方发布包核对版本和目标平台，不执行下载的程序或发起模型请求

use super::archive::{CancellableFile, RemoteZip, bounded, download, invalid};
use super::selection::{Architecture, ClientKind, Platform, ReleaseTarget};
use gateway_core::task::WorkerTaskError;
use std::io::Read;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Release {
    pub(crate) version: String,
    pub(crate) build: Option<String>,
    pub(crate) url: String,
    pub(crate) sha512: Option<String>,
}

pub(super) const MAX_ASAR_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) async fn verify(
    client: &reqwest::Client,
    target: ReleaseTarget,
    version: &str,
    url: &str,
    sha512: Option<&str>,
    artifact_dir: &std::path::Path,
) -> Result<u64, WorkerTaskError> {
    match (target.client, target.platform) {
        (ClientKind::Desktop, Platform::Macos) => {
            let url = url.strip_suffix(".dmg").ok_or_else(invalid)?;
            let archive = RemoteZip::open(client, format!("{url}.zip")).await?;
            let asar = archive
                .read(
                    "Antigravity.app/Contents/Resources/app.asar",
                    MAX_ASAR_BYTES,
                )
                .await?;
            if asar_version(&asar)? != version {
                return Err(invalid());
            }
            let executable = archive
                .read("Antigravity.app/Contents/MacOS/Antigravity", 1024 * 1024)
                .await?;
            architecture(&executable, target)?;
            archive
                .inspect(
                    "Antigravity.app/Contents/Resources/bin/language_server",
                    MAX_BINARY_BYTES,
                    move |reader| verify_binary(reader, target, None),
                )
                .await
        }
        _ => {
            let file = download(client, url, sha512, artifact_dir).await?;
            // 取消 worker 时同步中止阻塞解包，临时文件由解析任务退出时关闭
            let (file, _guard) = CancellableFile::new(file);
            let version = version.to_owned();
            tokio::task::spawn_blocking(move || {
                if target.platform == Platform::Windows {
                    if target.client == ClientKind::Cli {
                        verify_binary(file, target, Some(&version))
                    } else {
                        super::installer::verify(file, target, &version)
                    }
                } else {
                    verify_tar(file, target, &version)
                }
            })
            .await
            .map_err(|e| invalid().with_source(e))?
        }
    }
}

pub(crate) fn asar_version(body: &[u8]) -> Result<String, WorkerTaskError> {
    let header_length = u32_at(body, 4)? as usize;
    let json_length = u32_at(body, 12)? as usize;
    let data_start = header_length.checked_add(8).ok_or_else(invalid)?;
    if json_length > MAX_ASAR_BYTES || json_length.checked_add(16).is_none_or(|n| n > data_start) {
        return Err(invalid());
    }
    let header: serde_json::Value =
        serde_json::from_slice(body.get(16..16 + json_length).ok_or_else(invalid)?)
            .map_err(|e| invalid().with_source(e))?;
    let package = &header["files"]["package.json"];
    let offset: usize = package["offset"]
        .as_str()
        .ok_or_else(invalid)?
        .parse()
        .map_err(|_| invalid())?;
    let size = package["size"]
        .as_u64()
        .filter(|n| *n <= 64 * 1024)
        .ok_or_else(invalid)? as usize;
    let start = data_start.checked_add(offset).ok_or_else(invalid)?;
    let end = start.checked_add(size).ok_or_else(invalid)?;
    let package: serde_json::Value =
        serde_json::from_slice(body.get(start..end).ok_or_else(invalid)?)
            .map_err(|e| invalid().with_source(e))?;
    if package["name"] != "antigravity" {
        return Err(invalid());
    }
    package["version"]
        .as_str()
        .filter(|v| super::selection::valid_version(v))
        .map(str::to_owned)
        .ok_or_else(invalid)
}

pub(crate) fn architecture(body: &[u8], target: ReleaseTarget) -> Result<(), WorkerTaskError> {
    let arm = target.arch == Architecture::Arm64;
    let matches = match target.platform {
        Platform::Macos => {
            body.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
                && u32_at(body, 4)? == if arm { 0x0100_000c } else { 0x0100_0007 }
        }
        Platform::Linux => {
            body.starts_with(b"\x7fELF\x02\x01") && u16_at(body, 18)? == if arm { 183 } else { 62 }
        }
        Platform::Windows => {
            let pe = pe_offset(body)?;
            u16_at(body, pe + 4)? == if arm { 0xaa64 } else { 0x8664 }
        }
    };
    if matches { Ok(()) } else { Err(invalid()) }
}

pub(crate) fn verify_tar(
    file: impl Read,
    target: ReleaseTarget,
    version: &str,
) -> Result<u64, WorkerTaskError> {
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder.take(2 * 1024 * 1024 * 1024));
    let mut found_version = false;
    let mut found_executable = false;
    let mut changelist = None;
    for (index, entry) in archive
        .entries()
        .map_err(|e| invalid().with_source(e))?
        .enumerate()
    {
        if index >= 16_384 {
            return Err(invalid());
        }
        let mut entry = entry.map_err(|e| invalid().with_source(e))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| invalid().with_source(e))?
            .into_owned();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if target.client == ClientKind::Cli && matches!(name, "antigravity" | "antigravity.exe") {
            if found_executable || entry.size() > MAX_BINARY_BYTES {
                return Err(invalid());
            }
            changelist = Some(verify_binary(&mut entry, target, Some(version))?);
            found_version = true;
            found_executable = true;
        } else if target.client == ClientKind::Desktop {
            if path.ends_with("resources/app.asar") {
                if found_version || asar_version(&bounded(&mut entry, MAX_ASAR_BYTES)?)? != version
                {
                    return Err(invalid());
                }
                found_version = true;
            } else if path.ends_with("resources/bin/language_server") {
                if changelist.is_some() || entry.size() > MAX_BINARY_BYTES {
                    return Err(invalid());
                }
                changelist = Some(verify_binary(&mut entry, target, None)?);
            } else if name == "antigravity" {
                if found_executable {
                    return Err(invalid());
                }
                let mut header = [0; 64];
                entry
                    .read_exact(&mut header)
                    .map_err(|e| invalid().with_source(e))?;
                architecture(&header, target)?;
                found_executable = true;
            }
        }
    }
    if found_version && found_executable {
        changelist.ok_or_else(invalid)
    } else {
        Err(invalid())
    }
}

pub(crate) fn verify_binary(
    mut reader: impl Read,
    target: ReleaseTarget,
    version: Option<&str>,
) -> Result<u64, WorkerTaskError> {
    let mut header = [0; 1024];
    reader
        .read_exact(&mut header)
        .map_err(|e| invalid().with_source(e))?;
    architecture(&header, target)?;
    // Go 制品中版本文件可能紧跟其他字符串，保留结尾并检查左侧数字边界，避免匹配更长版本的尾部
    let marker = version.map(|version| format!("{version}\n\0").into_bytes());
    // Go 制品的源码根目录携带实际 CL；发布目录编号、依赖版本不能代替这个值
    const PREFIX: &[u8] = b"googlefile:/google_src/files/";
    const SUFFIX: &[u8] = b"/depot/";
    let overlap = marker
        .as_ref()
        .map_or(0, Vec::len)
        .max(PREFIX.len() + 20 + SUFFIX.len());
    let mut tail = header.to_vec();
    let mut chunk = [0; 64 * 1024];
    let mut count = 1024u64;
    let mut found = marker.is_none();
    let mut changelist = None;
    loop {
        if !found && let Some(marker) = marker.as_deref() {
            found = tail
                .windows(marker.len() + 1)
                .any(|window| &window[1..] == marker && !matches!(window[0], b'0'..=b'9' | b'.'));
        }
        for (offset, candidate) in tail.windows(PREFIX.len()).enumerate() {
            if candidate != PREFIX {
                continue;
            }
            let rest = &tail[offset + PREFIX.len()..];
            let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
            if !rest[digits..].starts_with(SUFFIX) {
                continue;
            }
            let value = std::str::from_utf8(&rest[..digits])
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|value| *value > 0)
                .ok_or_else(invalid)?;
            if changelist.is_some_and(|previous| previous != value) {
                return Err(invalid());
            }
            changelist = Some(value);
        }
        let keep = tail.len().saturating_sub(overlap);
        tail.drain(..keep);
        let size = reader
            .read(&mut chunk)
            .map_err(|e| invalid().with_source(e))?;
        if size == 0 {
            break;
        }
        count += size as u64;
        if count > MAX_BINARY_BYTES {
            return Err(invalid());
        }
        tail.extend_from_slice(&chunk[..size]);
    }
    if found {
        changelist.ok_or_else(invalid)
    } else {
        Err(invalid())
    }
}

fn pe_offset(body: &[u8]) -> Result<usize, WorkerTaskError> {
    if !body.starts_with(b"MZ") {
        return Err(invalid());
    }
    let offset = u32_at(body, 0x3c)? as usize;
    if body.get(offset..offset + 4) != Some(b"PE\0\0") {
        return Err(invalid());
    }
    Ok(offset)
}

fn u16_at(body: &[u8], offset: usize) -> Result<u16, WorkerTaskError> {
    Ok(u16::from_le_bytes(
        body.get(offset..offset + 2)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?,
    ))
}
fn u32_at(body: &[u8], offset: usize) -> Result<u32, WorkerTaskError> {
    Ok(u32::from_le_bytes(
        body.get(offset..offset + 4)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?,
    ))
}
