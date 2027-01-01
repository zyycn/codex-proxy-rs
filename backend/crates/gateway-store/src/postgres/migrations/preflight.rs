//! 只对照已应用前缀和待迁移对象的输入结构，发行清单中的内容不作为 SQL 执行

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use gateway_admin::ports::store::{AdminStoreResult, MigrationReadiness, MigrationStore};
use serde::Deserialize;
use sqlx::PgPool;

use super::{
    catalog::{self, Repair, valid_digest},
    history, history_conflict, invalid,
};
use crate::{StoreResult, admin_store_error, postgres_unavailable};

pub(crate) struct PgMigrationStore(pub(crate) PgPool);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: u32,
    release_sha256: String,
    target: usize,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    version: i64,
    #[serde(deserialize_with = "decode_checksum")]
    checksum: [u8; 48],
    changes: BTreeMap<String, Option<String>>,
    repair: Option<Repair>,
}

fn decode_checksum<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<[u8; 48], D::Error> {
    let mut bytes = [0; 48];
    let value = String::deserialize(deserializer)?;
    hex::decode_to_slice(value, &mut bytes).map_err(serde::de::Error::custom)?;
    Ok(bytes)
}

impl Step {
    fn inputs(&self) -> impl Iterator<Item = &String> {
        self.changes
            .keys()
            .chain(self.repair.iter().map(|r| &r.object))
    }
}

impl Manifest {
    fn valid(&self, release: &str) -> bool {
        if self.schema_version != 1
            || self.release_sha256 != release
            || self.target == 0
            || self.steps.len() != self.target
        {
            return false;
        }
        let mut objects = BTreeMap::new();
        for (number, step) in (1..).zip(&self.steps) {
            if step.version != number {
                return false;
            }
            if let Some(rule) = &step.repair
                && (!rule.valid() || objects.get(&rule.object).copied() != Some(&rule.expected))
            {
                return false;
            }
            for (name, digest) in &step.changes {
                if name.is_empty()
                    || name.len() > 160
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'))
                {
                    return false;
                }
                match digest {
                    Some(hash) if valid_digest(hash) => {
                        objects.insert(name, hash);
                    }
                    None if objects.remove(name).is_some() => {}
                    _ => return false,
                }
            }
        }
        !objects.is_empty()
    }

    async fn inspect(&self, pool: &PgPool) -> StoreResult<MigrationReadiness> {
        let mut tx = pool
            .begin()
            .await
            .map_err(|e| postgres_unavailable("begin update preflight", e))?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(|e| postgres_unavailable("isolate update preflight", e))?;
        sqlx::query("SET LOCAL statement_timeout = '4s'")
            .execute(&mut *tx)
            .await
            .map_err(|e| postgres_unavailable("bound update preflight", e))?;
        let applied = history(&mut *tx).await?;
        let expected = self
            .steps
            .iter()
            .map(|step| (step.version, step.checksum.as_slice()));
        let conflict = history_conflict(&applied, expected)
            .or_else(|| applied.get(self.steps.len()).map(|row| row.version))
            .or_else(|| applied.is_empty().then_some(1));
        let result = if let Some(version) = conflict {
            MigrationReadiness::HistoryConflict { version }
        } else {
            let names: BTreeSet<_> = self.steps[applied.len()..]
                .iter()
                .flat_map(Step::inputs)
                .map(|key| key.split(':').next().unwrap_or_default())
                .collect();
            if names.is_empty() {
                MigrationReadiness::Ready {
                    repairs: Vec::new(),
                }
            } else {
                let names: Vec<_> = names.into_iter().collect();
                self.compare(applied.len(), &catalog::inspect(&mut tx, &names).await?)
            }
        };
        tx.commit()
            .await
            .map_err(|e| postgres_unavailable("finish update preflight", e))?;
        Ok(result)
    }

    fn compare(&self, applied: usize, actual: &BTreeMap<String, String>) -> MigrationReadiness {
        // 只检查第一次会触碰该对象的步骤，后面的步骤消费前一步的输出
        let baseline: BTreeMap<_, _> = self.steps[..applied]
            .iter()
            .flat_map(|step| &step.changes)
            .collect();
        let mut checked = BTreeSet::new();
        let mut repairs = Vec::new();
        for step in &self.steps[applied..] {
            for key in step.inputs() {
                if !checked.insert(key) {
                    continue;
                }
                let expected = baseline.get(key).copied().and_then(Option::as_ref);
                let observed = actual.get(key);
                if expected == observed {
                    continue;
                }
                if step
                    .repair
                    .as_ref()
                    .is_some_and(|rule| rule.object == *key && observed == Some(&rule.observed))
                {
                    repairs.push(step.version);
                } else {
                    return MigrationReadiness::SchemaConflict {
                        version: step.version,
                        object: key.clone(),
                    };
                }
            }
        }
        MigrationReadiness::Ready { repairs }
    }
}

#[async_trait]
impl MigrationStore for PgMigrationStore {
    async fn preflight(
        &self,
        release_sha256: &str,
        manifest: &[u8],
    ) -> AdminStoreResult<MigrationReadiness> {
        let manifest = serde_json::from_slice::<Manifest>(manifest)
            .ok()
            .filter(|m| m.valid(release_sha256))
            .ok_or_else(|| {
                admin_store_error("migrations", invalid("invalid migration manifest"))
            })?;
        tokio::time::timeout(Duration::from_secs(5), manifest.inspect(&self.0))
            .await
            .map_err(|e| postgres_unavailable("update preflight timeout", e))
            .and_then(|result| result)
            .map_err(|e| admin_store_error("migrations", e))
    }
}
