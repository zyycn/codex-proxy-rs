//! 发行预检与启动修复使用同一份目录查询和同一组结构匹配规则

use std::collections::BTreeMap;

use serde::Deserialize;
use sqlx::PgConnection;

use crate::{StoreResult, postgres_unavailable};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Repair {
    pub(super) object: String,
    pub(super) observed: String,
    pub(super) expected: String,
}

pub(super) fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

impl Repair {
    pub(super) fn valid(&self) -> bool {
        !self.object.is_empty()
            && self.object.len() <= 63
            && self
                .object
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            && self.observed != self.expected
            && [&self.observed, &self.expected]
                .iter()
                .all(|s| valid_digest(s))
    }
}

pub(super) async fn inspect(
    conn: &mut PgConnection,
    names: &[&str],
) -> StoreResult<BTreeMap<String, String>> {
    sqlx::query_scalar::<_, sqlx::types::Json<_>>(include_str!("catalog.sql"))
        .bind(names)
        .fetch_one(conn)
        .await
        .map(|data| data.0)
        .map_err(|e| postgres_unavailable("inspect PostgreSQL migration inputs", e))
}
