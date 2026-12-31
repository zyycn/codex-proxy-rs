//! 控制面替换事务的修订冲突与设置保留测试

use chrono::Utc;

use super::{TestDatabase, runtime_settings::settings_with_margin};

#[tokio::test]
async fn control_plane_replacement_commits_one_writer_per_revision_and_preserves_newer_settings() {
    use gateway_store::postgres::{
        AdminAuditActorKind, AdminAuditEvent, ControlPlaneReplacement, ControlPlaneRepository,
        PgControlPlaneRepository,
    };
    use gateway_store::{ConflictKind, StoreError};
    let Some(database) = TestDatabase::create("settings_compare_replace").await else {
        return;
    };
    let repository = PgControlPlaneRepository::new(database.pool.clone());
    let revision = repository
        .load_control_plane()
        .await
        .unwrap()
        .settings
        .config_revision;
    let replacement = |id: &str, margin| ControlPlaneReplacement {
        expected_revision: revision,
        settings: settings_with_margin(margin),
        audit: AdminAuditEvent {
            id: id.into(),
            actor_kind: AdminAuditActorKind::System,
            actor_admin_user_id: None,
            actor_ref: "system".into(),
            admin_request_id: Some(id.into()),
            action: "settings.replace".into(),
            entity_kind: "runtime_settings".into(),
            entity_ref: "1".into(),
            config_revision: None,
            changed_fields: Vec::new(),
            created_at: Utc::now(),
        },
    };
    let mut customized = replacement("first", 1800);
    customized
        .settings
        .values
        .openai_request_settings
        .oauth_guardian_review_model = false;
    customized
        .settings
        .values
        .openai_request_settings
        .request_country = gateway_core::settings::OpenAiRequestCountry::Custom {
        country: "CA".into(),
    };
    let (first, second) = tokio::join!(
        repository.replace_control_plane(customized),
        repository.replace_control_plane(replacement("second", 7200)),
    );
    let (saved, conflict) = match (first, second) {
        (Ok(saved), Err(error)) | (Err(error), Ok(saved)) => (saved.settings, error),
        other => panic!("expected exactly one successful transaction: {other:?}"),
    };
    assert!(matches!(
        conflict,
        StoreError::Conflict {
            kind: ConflictKind::StaleRevision,
            ..
        }
    ));
    let current = repository.load_control_plane().await.unwrap().settings;
    assert_eq!(current.config_revision.get(), revision.get() + 1);
    assert_eq!(current.values, saved.values);
    let audit_count: i64 = sqlx::query_scalar(
        "select count(*) from admin_audit_events where action = 'settings.replace'",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(audit_count, 1);
    // 轮换密钥后仍可提交原设置草稿，同时保留新密钥
    let mut key_audit = replacement("key", 3600).audit;
    key_audit.action = "settings.admin_key".into();
    repository
        .replace_admin_api_key(Some("new-test-key".into()), key_audit)
        .await
        .unwrap();
    let mut draft = replacement("after-key", 3600);
    draft.expected_revision = saved.config_revision;
    draft.settings.values = saved.values.clone();
    draft.settings.values.reset_credit_lead_minutes = 31;
    draft.settings.values.account_warmup_model = Some("test-model".into());
    let committed = repository
        .replace_control_plane(draft.clone())
        .await
        .unwrap();
    assert_eq!(
        committed.settings.config_revision.get(),
        saved.config_revision.get() + 2
    );
    let fields: Vec<String> =
        sqlx::query_scalar("select changed_fields from admin_audit_events where id = 'after-key'")
            .fetch_one(&database.pool)
            .await
            .unwrap();
    assert_eq!(
        fields,
        ["account_warmup_model", "reset_credit_lead_minutes"]
    );
    assert!(matches!(
        repository.replace_control_plane(draft).await,
        Err(StoreError::Conflict {
            kind: ConflictKind::StaleRevision,
            ..
        })
    ));
    assert_eq!(
        repository
            .load_control_plane()
            .await
            .unwrap()
            .settings
            .admin_api_key
            .as_deref(),
        Some("new-test-key")
    );
    database.close().await;
}

#[tokio::test]
async fn admin_authentication_observes_key_rotation_and_revocation_immediately() {
    use gateway_admin::model::{MutationActor, MutationContext, settings::AdminApiKey};

    let Some((database, bundle)) = TestDatabase::with_bundle("admin_key").await else {
        return;
    };
    let auth = bundle.admin_ports().auth();
    let settings = bundle.admin_ports().settings();
    let context = MutationContext {
        actor: MutationActor::System,
        request_id: "key-rotation".into(),
    };
    assert!(auth.load_admin_api_key().await.unwrap().is_none());
    for value in ["first-test-key", "second-test-key"] {
        settings
            .replace_admin_api_key(AdminApiKey::new(value), &context)
            .await
            .unwrap();
        assert!(settings.admin_api_key_exists().await.unwrap());
        let key = auth.load_admin_api_key().await.unwrap().unwrap();
        assert!(key.expose_for_auth() == value);
    }
    settings.delete_admin_api_key(&context).await.unwrap();
    assert!(!settings.admin_api_key_exists().await.unwrap());
    assert!(auth.load_admin_api_key().await.unwrap().is_none());
    drop(auth);
    drop(settings);
    drop(bundle);
    database.close().await;
}
