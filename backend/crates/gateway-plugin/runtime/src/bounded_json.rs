//! 按日志输入或观察正文的字节预算写出 JSON

use std::io;

struct Limited<W> {
    writer: W,
    remaining: usize,
}

impl<W: io::Write> io::Write for Limited<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let written = self.writer.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

// 按实际编码计入转义和标点，仅校验大小时用 io::sink 避免保留第二份输入
pub(crate) fn write<W: io::Write>(
    value: &serde_json::Value,
    maximum_bytes: usize,
    writer: W,
) -> serde_json::Result<W> {
    let mut output = Limited {
        writer,
        remaining: maximum_bytes,
    };
    serde_json::to_writer(&mut output, value)?;
    Ok(output.writer)
}
