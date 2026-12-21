//! 接收 JSON 正文时预计算长字符串的 SHA-256，最终只按完整字节相等复用

use std::{collections::HashMap, ops::Range, sync::Arc};

use bytes::Bytes;
use memchr::memchr2_iter;
use sha2::{Digest, Sha256};

// 短字段直接参加历史计算，避免为常见小请求建索引
const MIN_BYTES: usize = 4 * 1024;
type DigestBytes = [u8; 32];
type Candidates = HashMap<(usize, [u8; 16]), (Range<usize>, DigestBytes)>;

fn key(bytes: &[u8]) -> (usize, [u8; 16]) {
    // 长度和中段仅用于定位候选，命中后仍核对全部字节
    let mut sample = [0; 16];
    let mid = bytes.len() / 2;
    sample.copy_from_slice(&bytes[mid..mid + 16]);
    (bytes.len(), sample)
}

/// 索引和原文来自同一缓冲区，候选冲突或内容改写只会导致重新计算
pub struct StringDigests {
    body: Bytes,
    candidates: Candidates,
}

impl StringDigests {
    #[must_use]
    pub fn is_large(bytes: &[u8]) -> bool {
        bytes.len() >= MIN_BYTES
    }

    #[must_use]
    pub fn lookup(&self, bytes: &[u8]) -> Option<DigestBytes> {
        if !Self::is_large(bytes) {
            return None;
        }
        let (range, digest) = self.candidates.get(&key(bytes))?;
        (&self.body[range.clone()] == bytes).then_some(*digest)
    }
}

/// 提取引号与转义符之间的连续字节段，不解释 JSON，转义后的正文由最终匹配重新计算
#[derive(Default)]
pub struct JsonBodyBuffer {
    bytes: Vec<u8>,
    candidates: Candidates,
    start: usize,
    hashed: usize,
    digest: Sha256,
}

impl JsonBodyBuffer {
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// 上限由入口在追加前校验，扩容不能超出同一解压预算
    pub fn append(&mut self, chunk: &[u8], limit: usize) {
        let offset = self.bytes.len();
        let required = offset + chunk.len();
        if required > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(required)
                .min(limit);
            self.bytes.reserve_exact(capacity - offset);
        }
        self.bytes.extend_from_slice(chunk);
        for end in memchr2_iter(b'"', b'\\', chunk).map(|pos| offset + pos) {
            let field = &self.bytes[self.start..end];
            if StringDigests::is_large(field) {
                self.digest.update(&self.bytes[self.hashed..end]);
                self.candidates.insert(
                    key(field),
                    (self.start..end, self.digest.finalize_reset().into()),
                );
            }
            self.start = end + 1;
            self.hashed = self.start;
        }
        if self.bytes.len() - self.start >= MIN_BYTES {
            self.digest.update(&self.bytes[self.hashed..]);
            self.hashed = self.bytes.len();
        }
    }

    #[must_use]
    pub fn finish(self) -> (Bytes, Option<Arc<StringDigests>>) {
        let body = Bytes::from(self.bytes);
        let index = (!self.candidates.is_empty()).then(|| {
            Arc::new(StringDigests {
                body: body.clone(),
                candidates: self.candidates,
            })
        });
        (body, index)
    }
}
