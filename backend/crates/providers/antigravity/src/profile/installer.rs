//! 读取 Windows 安装器内的 7z 应用包，将版本与 language server 的 CL 绑定核验

use super::archive::{bounded, invalid};
use super::artifact::{MAX_ASAR_BYTES, MAX_BINARY_BYTES, asar_version, verify_binary};
use super::selection::ReleaseTarget;
use gateway_core::task::WorkerTaskError;
use std::io::{self, Read, Seek, SeekFrom};

pub(crate) fn verify(
    mut file: impl Read + Seek,
    target: ReleaseTarget,
    version: &str,
) -> Result<u64, WorkerTaskError> {
    let mut prefix = Vec::new();
    file.by_ref()
        .take(2 * 1024 * 1024)
        .read_to_end(&mut prefix)
        .map_err(|e| invalid().with_source(e))?;
    let start = prefix
        .windows(8)
        .position(|bytes| bytes == b"7z\xbc\xaf\x27\x1c\0\x04")
        .ok_or_else(invalid)? as u64;
    file.seek(SeekFrom::Start(start))
        .map_err(|e| invalid().with_source(e))?;
    let source = Payload { file, start };
    let mut archive = sevenz_rust2::ArchiveReader::new_with_memory_limit(
        source,
        sevenz_rust2::Password::empty(),
        // 官方 NSIS 应用包使用 256 MiB 字典，另预留 1 MiB 解码状态，线程限制为一个
        257 * 1024,
    )
    .map_err(|e| invalid().with_source(e))?;
    archive.set_thread_count(1);
    let files = &archive.archive().files;
    if files.len() > 16_384
        || files
            .iter()
            .try_fold(0u64, |sum, file| sum.checked_add(file.size))
            .is_none_or(|size| size > 2 * 1024 * 1024 * 1024)
    {
        return Err(invalid());
    }
    let mut found_version = false;
    let mut changelist = None;
    archive
        .for_each_entries(|entry, reader| {
            let result = (|| {
                if entry.is_directory || entry.is_anti_item {
                    return Ok(());
                }
                match entry.name.as_str() {
                    "resources/app.asar" => {
                        if found_version
                            || entry.size > MAX_ASAR_BYTES as u64
                            || asar_version(&bounded(reader, MAX_ASAR_BYTES)?)? != version
                        {
                            return Err(invalid());
                        }
                        found_version = true;
                    }
                    "resources/bin/language_server.exe" => {
                        if changelist.is_some() || entry.size > MAX_BINARY_BYTES {
                            return Err(invalid());
                        }
                        changelist = Some(verify_binary(reader, target, None)?);
                    }
                    _ => {}
                }
                Ok(())
            })();
            result.map_err(|_| {
                sevenz_rust2::Error::Other("Antigravity Windows 制品内容无效".into())
            })?;
            Ok(true)
        })
        .map_err(|e| invalid().with_source(e))?;
    if found_version {
        changelist.ok_or_else(invalid)
    } else {
        Err(invalid())
    }
}

/// 安装器前缀不属于 7z，解码器的偏移必须以实际签名为零点
struct Payload<R> {
    file: R,
    start: u64,
}
impl<R: Read> Read for Payload<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.file.read(buffer)
    }
}
impl<R: Seek> Seek for Payload<R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let from = match from {
            SeekFrom::Start(offset) => SeekFrom::Start(
                self.start
                    .checked_add(offset)
                    .ok_or(io::ErrorKind::InvalidInput)?,
            ),
            other => other,
        };
        self.file
            .seek(from)?
            .checked_sub(self.start)
            .ok_or_else(|| io::ErrorKind::InvalidInput.into())
    }
}
