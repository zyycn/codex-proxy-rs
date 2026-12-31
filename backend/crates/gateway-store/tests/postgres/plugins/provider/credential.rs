//! 验证自定义认证文档的持久化、轮换冲突和实例范围

use super::{Fixture, context, create_account, instance, owner};
use gateway_admin::{
    model::plugin_provider::ProviderCredentialRequest,
    ports::{
        plugin_resources::PluginResourceStore, plugins::PluginStore, store::AdminStoreErrorKind,
    },
};
use gateway_store::postgres::PgPluginStore;
use secrecy::ExposeSecret as _;
use serde_json::Value;

#[tokio::test]
async fn concurrent_rotations_commit_only_the_winning_document_and_reject_stale_reads() {
    let Some(f) = Fixture::new("provider_rotation").await else {
        return;
    };
    let first = f.account("one").await;
    let request = |revision| ProviderCredentialRequest {
        account_id: first.account_id.clone(),
        credential_revision: revision,
    };
    let rotation = |generation| {
        let mut update = create_account("one");
        update.expected_revision = Some(first.revision);
        update.name = format!("rotation-{generation}");
        update.authentication_kind = "my-auth_v3".into();
        let doc = serde_json::json!({
            "schema_version":generation,
            "material":{"private":{"segments":[generation,null,{"active":true}]}}
        });
        update.credential = Some(doc.to_string().into());
        (update, doc)
    };
    let (a, doc_a) = rotation(45);
    let (b, doc_b) = rotation(46);
    let ctx = context();
    let (left, right) = tokio::join!(
        f.store.save_provider_account(&f.owner, a, &ctx),
        f.store.save_provider_account(&f.owner, b, &ctx)
    );
    let (committed, conflict, expected) = match (left, right) {
        (Ok(saved), Err(conflict)) => (saved, conflict, doc_a),
        (Err(conflict), Ok(saved)) => (saved, conflict, doc_b),
        _ => panic!("并发轮换应且仅应成功一次"),
    };
    assert_eq!(conflict.kind(), AdminStoreErrorKind::Conflict);
    let current = committed.value;
    assert_eq!(
        current.name,
        format!("rotation-{}", expected["schema_version"])
    );
    assert_eq!(current.authentication_kind, "my-auth_v3");
    assert_eq!(current.credential_revision, first.credential_revision + 1);
    assert_eq!(current.revision, first.revision + 1);
    let reopened = PgPluginStore::new(f.db.pool.clone());
    assert!(
        reopened
            .provider_credential(&f.owner, request(first.credential_revision))
            .await
            .is_err()
    );
    let credential = reopened
        .provider_credential(&f.owner, request(current.credential_revision))
        .await
        .unwrap();
    assert!(serde_json::from_str::<Value>(credential.expose_secret()).unwrap() == expected);
    let stored: Value =
        sqlx::query_scalar("select provider_credentials_json from provider_accounts where id=$1")
            .bind(&first.account_id)
            .fetch_one(&f.db.pool)
            .await
            .unwrap();
    assert!(stored == expected);
    f.db.close().await;
}

#[tokio::test]
async fn candidate_authentication_kinds_are_distinct_scoped_and_include_disabled_accounts() {
    let Some(f) = Fixture::new("provider_auth").await else {
        return;
    };
    let id = &f.owner.instance_id;
    assert!(
        f.store
            .provider_authentication_kinds(id)
            .await
            .unwrap()
            .is_empty()
    );
    f.account("primary").await;
    f.account("duplicate").await;
    let mut disabled = create_account("secondary");
    disabled.authentication_kind = "User OAuth:flow.v2".into();
    disabled.enabled = false;
    let revision = f
        .store
        .save_provider_account(&f.owner, disabled, &context())
        .await
        .unwrap()
        .revision
        .unwrap();
    for invalid_kind in [
        " ".to_owned(),
        "\u{2002}".into(),
        "bad\nidentifier".into(),
        "x".repeat(129),
    ] {
        let mut invalid = create_account("invalid");
        invalid.authentication_kind = invalid_kind;
        assert!(
            f.store
                .save_provider_account(&f.owner, invalid, &context())
                .await
                .is_err()
        );
    }
    let mut stopped = f.instance;
    stopped.enabled = false;
    let previous = f
        .store
        .save_instance(stopped, revision, &context())
        .await
        .unwrap();
    let other = f
        .store
        .save_instance(
            instance(&f.owner.artifact_sha256, "p-other"),
            previous.config_revision,
            &context(),
        )
        .await
        .unwrap();
    let mut different = create_account("primary");
    different.authentication_kind = "custom".into();
    f.store
        .save_provider_account(&owner(&other.instance), different, &context())
        .await
        .unwrap();
    assert_eq!(
        f.store.provider_authentication_kinds(id).await.unwrap(),
        ["User OAuth:flow.v2", "x-api-key"]
    );
    assert_eq!(
        f.store
            .provider_authentication_kinds(&other.instance.id)
            .await
            .unwrap(),
        ["custom"]
    );
    f.db.close().await;
}
