//! 从同一份已校验内容计算 tar 大小、生成确定性归档与 SHA-256 校验文件

use std::{
    fs,
    io::{self, Read as _, Seek as _, Write as _},
    path::{Path, PathBuf},
};

use flate2::{Compression, GzBuilder};
use sha2::{Digest as _, Sha256};
use tar::{Builder, EntryType, Header, HeaderMode};
use tempfile::NamedTempFile;

use super::{input::Prepared, io_failure, package_limit};
use crate::{Failure, MAXIMUM_COMPRESSED_BYTES, MAXIMUM_EXPANDED_BYTES};

pub(super) fn check_size(prepared: &Prepared) -> Result<(), Failure> {
    write_tar(io::sink(), prepared)
}

pub(super) fn write(
    directory: &Path,
    name: &str,
    prepared: &Prepared,
) -> Result<(PathBuf, PathBuf, String), Failure> {
    let archive_path = directory.join(name);
    let checksum_path = directory.join(format!("{name}.sha256"));
    let output_error = |err| io_failure(directory, err);
    fs::create_dir_all(directory).map_err(output_error)?;
    if checksum_path.is_dir() {
        return Err(Failure::new("file_error", "校验文件路径已被目录占用").file(&checksum_path));
    }
    let mut archive = NamedTempFile::new_in(directory).map_err(output_error)?;
    let mut encoder = GzBuilder::new()
        .mtime(0)
        .write(archive.as_file_mut(), Compression::best());
    write_tar(&mut encoder, prepared)?;
    let file = encoder.finish().map_err(output_error)?;
    file.sync_all().map_err(output_error)?;
    if file.metadata().map_err(output_error)?.len() > MAXIMUM_COMPRESSED_BYTES {
        return Err(package_limit());
    }
    file.rewind().map_err(output_error)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(output_error)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    let digest = hex::encode(hash.finalize());

    // 两个文件都准备好后再更换输出，避免压缩或写校验文件失败时留下半成品
    let mut checksum = NamedTempFile::new_in(directory).map_err(output_error)?;
    writeln!(checksum, "{digest}  {name}").map_err(output_error)?;
    checksum.as_file().sync_all().map_err(output_error)?;
    archive
        .persist(&archive_path)
        .map_err(|e| io_failure(&archive_path, e.error))?;
    checksum
        .persist(&checksum_path)
        .map_err(|e| io_failure(&checksum_path, e.error))?;
    Ok((archive_path, checksum_path, digest))
}

fn write_tar(writer: impl io::Write, prepared: &Prepared) -> Result<(), Failure> {
    let mut archive = Builder::new(LimitedWriter {
        inner: writer,
        remaining: MAXIMUM_EXPANDED_BYTES,
    });
    archive.mode(HeaderMode::Deterministic);
    let mut append = || -> io::Result<()> {
        append_file(&mut archive, "plugin.json", &prepared.encoded, 0o644)?;
        for (path, bytes) in &prepared.files {
            let mode = if path == &prepared.manifest.main {
                0o755
            } else {
                0o644
            };
            append_file(&mut archive, path, bytes, mode)?;
        }
        archive.finish()
    };
    append().map_err(|err| {
        if err.kind() == io::ErrorKind::FileTooLarge {
            package_limit()
        } else {
            Failure::new("archive_error", format!("生成归档失败，{err}"))
        }
    })
}

fn append_file<W: io::Write>(
    archive: &mut Builder<W>,
    path: &str,
    bytes: &[u8],
    mode: u32,
) -> io::Result<()> {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(bytes.len() as u64);
    header.set_cksum();
    archive.append_data(&mut header, path, bytes)
}

// 展开上限还包含长路径扩展头和 tar 对齐填充
struct LimitedWriter<W> {
    inner: W,
    remaining: u64,
}

impl<W: io::Write> io::Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let written = self.inner.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
