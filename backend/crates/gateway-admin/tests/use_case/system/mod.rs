//! 系统管理用例测试

mod preflight;
mod service;

use gateway_admin::ports::store::{AdminStoreResult, MigrationReadiness, MigrationStore};

pub(super) struct TestMigrations;

#[async_trait::async_trait]
impl MigrationStore for TestMigrations {
    async fn preflight(&self, _: &str, manifest: &[u8]) -> AdminStoreResult<MigrationReadiness> {
        Ok(match manifest {
            b"valid" => MigrationReadiness::Ready { repairs: vec![] },
            b"repairs" => MigrationReadiness::Ready {
                repairs: vec![7, 9],
            },
            b"history" => MigrationReadiness::HistoryConflict { version: 7 },
            b"schema" => MigrationReadiness::SchemaConflict {
                version: 8,
                object: "test_view".into(),
            },
            _ => panic!("unexpected migration manifest"),
        })
    }
}
