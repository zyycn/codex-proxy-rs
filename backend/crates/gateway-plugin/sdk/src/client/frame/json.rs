//! 让所有发送端 JSON 遵守接收端解析深度，超限时在写入或排队前返回错误

use std::io;

use serde::Serialize;
use serde_json::ser::{CompactFormatter, Formatter};

// serde_json 默认允许 127 层非标量值，编码时同步检查，避免再遍历一遍业务数据
#[derive(Default)]
struct BoundedDepth {
    depth: u8,
}

impl BoundedDepth {
    fn enter(&mut self) -> io::Result<()> {
        if self.depth == 127 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "plugin JSON nesting limit exceeded",
            ));
        }
        self.depth += 1;
        Ok(())
    }
}

impl Formatter for BoundedDepth {
    fn begin_array<W: io::Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.enter()?;
        CompactFormatter.begin_array(writer)
    }

    fn end_array<W: io::Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth -= 1;
        CompactFormatter.end_array(writer)
    }

    fn begin_object<W: io::Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.enter()?;
        CompactFormatter.begin_object(writer)
    }

    fn end_object<W: io::Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth -= 1;
        CompactFormatter.end_object(writer)
    }
}

pub(super) fn encode_json(value: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    struct Buffer(Vec<u8>);

    impl io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .try_reserve(bytes.len())
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut buffer = Buffer(Vec::new());
    let mut serializer =
        serde_json::Serializer::with_formatter(&mut buffer, BoundedDepth::default());
    value.serialize(&mut serializer)?;
    Ok(buffer.0)
}
