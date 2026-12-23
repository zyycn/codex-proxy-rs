//! 接收 JSON 正文时预计算长字符串的 SHA-256，最终只按完整字节相等复用

use std::{collections::HashMap, ops::Range, sync::Arc};

use bytes::Bytes;
use memchr::memchr2_iter;
use sha2::{Digest, Sha256};

// 短字段直接参加历史计算，避免为常见小请求建索引
const MIN_BYTES: usize = 4 * 1024;
type DigestBytes = [u8; 32];
type Candidates = HashMap<(usize, [u8; 48]), (Range<usize>, DigestBytes)>;

fn key(bytes: &[u8]) -> (usize, [u8; 48]) {
    // 等长的工具输出可能只在首尾不同，取样仅定位候选，命中后仍核对全部字节
    let mut sample = [0; 48];
    let mid = bytes.len() / 2;
    sample[..16].copy_from_slice(&bytes[..16]);
    sample[16..32].copy_from_slice(&bytes[mid - 8..mid + 8]);
    sample[32..].copy_from_slice(&bytes[bytes.len() - 16..]);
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

/// 只索引未转义的完整字符串，转义后的正文由最终匹配重新计算
#[derive(Default)]
pub struct JsonBodyBuffer {
    bytes: Vec<u8>,
    candidates: Candidates,
    start: Option<usize>,
    escaped: bool,
    escaped_byte: Option<usize>,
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
            if self.escaped_byte == Some(end) {
                continue;
            }
            if self.bytes[end] == b'\\' {
                // 转义符和被转义的引号可能分属两个上传块，后续片段不能单独命中
                self.escaped_byte = Some(end + 1);
                self.escaped = true;
                continue;
            }
            let Some(start) = self.start.take() else {
                self.start = Some(end + 1);
                self.hashed = end + 1;
                self.escaped = false;
                continue;
            };
            if self.escaped {
                if self.hashed > start {
                    self.digest = Sha256::new();
                }
                continue;
            }
            let field = &self.bytes[start..end];
            if StringDigests::is_large(field) {
                self.digest.update(&self.bytes[self.hashed..end]);
                self.candidates.insert(
                    key(field),
                    (start..end, self.digest.finalize_reset().into()),
                );
            }
        }
        if !self.escaped
            && self
                .start
                .is_some_and(|start| self.bytes.len() - start >= MIN_BYTES)
        {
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
