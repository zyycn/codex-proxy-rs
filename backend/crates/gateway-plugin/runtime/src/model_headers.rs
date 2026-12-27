//! 模型路由与模型中间件按头名称和原始值字节数共用的大小约束

pub(crate) const MAX_HEADERS: usize = 128;
const MAX_HEADER_NAME_BYTES: usize = 128;
pub(crate) const MAX_HEADER_VALUE_BYTES: usize = 16 * 1024;
const MAX_HEADER_TOTAL_BYTES: usize = 64 * 1024;

pub(crate) fn check_header_size(name: &str, value_bytes: usize) -> Result<(), ()> {
    if name.len() > MAX_HEADER_NAME_BYTES || value_bytes > MAX_HEADER_VALUE_BYTES {
        return Err(());
    }
    Ok(())
}

pub(crate) struct HeaderBudget {
    remaining: usize,
}

impl HeaderBudget {
    pub(crate) fn new(count: usize) -> Result<Self, ()> {
        if count > MAX_HEADERS {
            return Err(());
        }
        Ok(Self {
            remaining: MAX_HEADER_TOTAL_BYTES,
        })
    }

    pub(crate) fn consume(&mut self, name: &str, value_bytes: usize) -> Result<(), ()> {
        check_header_size(name, value_bytes)?;
        self.remaining = self
            .remaining
            .checked_sub(name.len() + value_bytes)
            .ok_or(())?;
        Ok(())
    }
}
