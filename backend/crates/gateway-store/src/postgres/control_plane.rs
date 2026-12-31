//! 控制面设置与 Key 修改的 revision 锁、条件写入和同事务审计

use async_trait::async_trait;
use gateway_admin::{
    model::client_keys::BatchUpdateClientKeys, ports::store::BatchClientKeyProfileMerger,
};
use sqlx::PgPool;

use crate::{Revision, StoreError, StoreResult, postgres_unavailable};

use super::{
    AdminAuditEvent, NewClientApiKey, RuntimeSettings, RuntimeSettingsUpdate,
    UpdateClientApiKeyDetails, append_admin_audit_event_in_transaction,
    bump_config_revision_in_transaction, delete_client_api_key_in_transaction,
    insert_client_api_key_in_transaction, load_runtime_settings_from_pool,
    load_runtime_settings_in_transaction, set_client_api_key_enabled_in_transaction,
    update_admin_api_key_in_transaction, update_client_api_key_in_transaction,
    update_runtime_settings_in_transaction,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlPlaneSnapshot {
    pub settings: RuntimeSettings,
}

#[derive(Debug, Clone)]
pub struct ControlPlaneReplacement {
    pub expected_revision: Revision,
    pub settings: RuntimeSettingsUpdate,
    pub audit: AdminAuditEvent,
}

#[async_trait]
pub trait ControlPlaneRepository: Send + Sync {
    async fn load_control_plane(&self) -> StoreResult<ControlPlaneSnapshot>;

    async fn replace_control_plane(
        &self,
        replacement: ControlPlaneReplacement,
    ) -> StoreResult<ControlPlaneSnapshot>;

    /// 更新 admin_api_key 字段并推进 config revision
    async fn replace_admin_api_key(
        &self,
        admin_api_key: Option<String>,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision>;

    async fn create_client_api_key(
        &self,
        key: NewClientApiKey,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision>;

    async fn update_client_api_key(
        &self,
        key: UpdateClientApiKeyDetails,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision>;

    async fn set_client_api_key_enabled(
        &self,
        id: &str,
        enabled: bool,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision>;

    async fn delete_client_api_key(
        &self,
        id: &str,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision>;
}

#[derive(Clone)]
pub struct PgControlPlaneRepository {
    pub(super) pool: PgPool,
}

impl PgControlPlaneRepository {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn load_admin_api_key(&self) -> StoreResult<Option<String>> {
        sqlx::query_scalar("select admin_api_key from runtime_settings where id = 1")
            .fetch_optional(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("load admin API key", source))?
            .ok_or_else(|| StoreError::NotFound {
                source: None,
                entity: "runtime settings",
                id: "1".to_owned(),
            })
    }
}

#[async_trait]
impl ControlPlaneRepository for PgControlPlaneRepository {
    async fn load_control_plane(&self) -> StoreResult<ControlPlaneSnapshot> {
        let settings = load_runtime_settings_from_pool(&self.pool).await?;
        Ok(ControlPlaneSnapshot { settings })
    }

    async fn replace_control_plane(
        &self,
        replacement: ControlPlaneReplacement,
    ) -> StoreResult<ControlPlaneSnapshot> {
        replacement.settings.validate()?;
        let mut transaction =
            self.pool.begin().await.map_err(|source| {
                postgres_unavailable("begin control plane replacement", source)
            })?;
        let result: StoreResult<_> = async {
            // 草稿可以跨过其他资源的发布，但不能覆盖读取之后的运行设置写入。
            let (last_settings_write, current) = sqlx::query_as::<_, (i64, i64)>(
                "select settings_revision, config_revision from runtime_settings where id = 1 for update",
            )
            .fetch_one(&mut *transaction)
            .await
            .map_err(|source| postgres_unavailable("lock control plane revision", source))?;
            if !i64::try_from(replacement.expected_revision.get())
                .is_ok_and(|read| (last_settings_write..=current).contains(&read))
            {
                return Err(StoreError::Conflict {
                    source: None,
                    entity: "runtime settings",
                    id: "1".to_owned(),
                    kind: crate::ConflictKind::StaleRevision,
                });
            }
            let (revision, previous) =
                update_runtime_settings_in_transaction(&mut transaction, &replacement.settings)
                    .await?;
            let saved = load_control_plane_in_transaction(&mut transaction).await?;
            let mut audit = replacement.audit;
            audit.changed_fields = settings_changed_fields(&previous, &saved.settings)?;
            append_admin_audit_event_in_transaction(&mut transaction, audit, revision)
                .await?;
            Ok(saved)
        }
        .await;
        match result {
            Ok(snapshot) => {
                transaction.commit().await.map_err(|source| {
                    postgres_unavailable("commit control plane replacement", source)
                })?;
                Ok(snapshot)
            }
            Err(error) => {
                let error = match transaction.rollback().await {
                    Ok(()) => error,
                    Err(cleanup) => error.with_cleanup(cleanup),
                };
                Err(error)
            }
        }
    }

    async fn replace_admin_api_key(
        &self,
        admin_api_key: Option<String>,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision> {
        self.apply_targeted_mutation(ControlPlaneMutation::SetAdminApiKey(admin_api_key), audit)
            .await
    }

    async fn create_client_api_key(
        &self,
        key: NewClientApiKey,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision> {
        self.apply_targeted_mutation(ControlPlaneMutation::CreateClientApiKey(key), audit)
            .await
    }

    async fn update_client_api_key(
        &self,
        key: UpdateClientApiKeyDetails,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision> {
        self.apply_targeted_mutation(ControlPlaneMutation::UpdateClientApiKey(key), audit)
            .await
    }

    async fn set_client_api_key_enabled(
        &self,
        id: &str,
        enabled: bool,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision> {
        self.apply_targeted_mutation(
            ControlPlaneMutation::SetClientApiKeyEnabled {
                id: id.to_owned(),
                enabled,
            },
            audit,
        )
        .await
    }

    async fn delete_client_api_key(
        &self,
        id: &str,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision> {
        self.apply_targeted_mutation(
            ControlPlaneMutation::DeleteClientApiKey(id.to_owned()),
            audit,
        )
        .await
    }
}

enum ControlPlaneMutation {
    BatchUpdateClientKeys(BatchUpdateClientKeys, BatchClientKeyProfileMerger),
    CreateClientApiKey(NewClientApiKey),
    UpdateClientApiKey(UpdateClientApiKeyDetails),
    SetClientApiKeyEnabled { id: String, enabled: bool },
    DeleteClientApiKey(String),
    SetAdminApiKey(Option<String>),
}

impl PgControlPlaneRepository {
    pub(super) async fn batch_update_client_keys(
        &self,
        command: BatchUpdateClientKeys,
        merge_profiles: BatchClientKeyProfileMerger,
        audit: AdminAuditEvent,
    ) -> StoreResult<Revision> {
        self.apply_targeted_mutation(
            ControlPlaneMutation::BatchUpdateClientKeys(command, merge_profiles),
            audit,
        )
        .await
    }

    async fn apply_targeted_mutation(
        &self,
        mutation: ControlPlaneMutation,
        mut audit: AdminAuditEvent,
    ) -> StoreResult<Revision> {
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin targeted control plane mutation", source)
        })?;
        let result: StoreResult<_> = async {
            let revision = bump_config_revision_in_transaction(&mut transaction).await?;
            match mutation {
                ControlPlaneMutation::BatchUpdateClientKeys(command, merge_profiles) => {
                    audit.changed_fields =
                        super::client_keys::batch_update_client_keys_in_transaction(
                            &mut transaction,
                            &command,
                            &merge_profiles,
                        )
                        .await?;
                }
                ControlPlaneMutation::CreateClientApiKey(key) => {
                    audit.changed_fields.push(if key.group_ids.is_empty() {
                        "routing_scope:all".to_owned()
                    } else {
                        "routing_scope:groups".to_owned()
                    });
                    insert_client_api_key_in_transaction(&mut transaction, &key).await?;
                }
                ControlPlaneMutation::UpdateClientApiKey(key) => {
                    audit.changed_fields =
                        update_client_api_key_in_transaction(&mut transaction, &key).await?;
                }
                ControlPlaneMutation::SetClientApiKeyEnabled { id, enabled } => {
                    audit.changed_fields =
                        set_client_api_key_enabled_in_transaction(&mut transaction, &id, enabled)
                            .await?;
                }
                ControlPlaneMutation::DeleteClientApiKey(id) => {
                    delete_client_api_key_in_transaction(&mut transaction, &id).await?;
                }
                ControlPlaneMutation::SetAdminApiKey(key) => {
                    update_admin_api_key_in_transaction(&mut transaction, key).await?;
                }
            }
            append_admin_audit_event_in_transaction(&mut transaction, audit, revision).await?;
            Ok(revision)
        }
        .await;
        match result {
            Ok(revision) => {
                transaction.commit().await.map_err(|source| {
                    postgres_unavailable("commit targeted control plane mutation", source)
                })?;
                Ok(revision)
            }
            Err(error) => {
                let error = match transaction.rollback().await {
                    Ok(()) => error,
                    Err(cleanup) => error.with_cleanup(cleanup),
                };
                Err(error)
            }
        }
    }
}

async fn load_control_plane_in_transaction(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> StoreResult<ControlPlaneSnapshot> {
    let settings = load_runtime_settings_in_transaction(transaction).await?;
    Ok(ControlPlaneSnapshot { settings })
}

// 比较补全默认值、合并各平台配置后的业务字段，排除版本、时间和独立管理的管理员密钥
fn settings_changed_fields(
    previous: &RuntimeSettings,
    saved: &RuntimeSettings,
) -> StoreResult<Vec<String>> {
    let values = |settings: &RuntimeSettings| {
        serde_json::to_value(&settings.values).map_err(|source| StoreError::InvalidData {
            entity: "runtime settings",
            message: "cannot compare settings for audit".to_owned(),
            source: Some(source.into()),
        })
    };
    let before = values(previous)?;
    let after = values(saved)?;
    let mut fields = Vec::new();
    if let serde_json::Value::Object(values) = after {
        for (field, value) in values {
            if before.get(&field) == Some(&value) {
                continue;
            }
            let name = match field.as_str() {
                "provider_settings"
                | "request_location"
                | "codex_privacy_policy"
                | "openai_request_settings"
                | "openai_websocket_pool"
                | "smart_scheduling"
                | "quota_reset_window_weights"
                | "prompt_rewrite_rules" => format!("{field}_json"),
                _ => field,
            };
            fields.push(name);
        }
    }
    for (changed, field) in [
        (
            previous.request_profiles != saved.request_profiles,
            "provider_request_profiles_json",
        ),
        (
            previous.model_mappings != saved.model_mappings,
            "model_mappings_json",
        ),
        (
            previous.rotation_strategy != saved.rotation_strategy,
            "rotation_strategy",
        ),
    ] {
        if changed {
            fields.push(field.to_owned());
        }
    }
    Ok(fields)
}
