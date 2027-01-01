//! 独立平台资源的管理校验、撤权复核与提交后发布

use super::plugins::TestPluginPorts;
use gateway_admin::{
    initialize_plugin_resources,
    model::{
        AdminErrorKind, MutationActor, MutationContext, Revision,
        plugin_provider::{
            ChangeProviderGroups, DeleteProviderAccount, EndpointAccountBinding, ProviderAccount,
            ProviderCatalog, ProviderCredential, ProviderCredentialRequest, ProviderExecutionCheck,
            ProviderGroup, ProviderModel, PublishProviderModels, SaveProviderAccount,
        },
        plugin_resources::{PluginResourceOwner, ResourceMutation},
    },
    ports::store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult},
};
use gateway_core::{routing::ConfigRevision, runtime::SnapshotControl};
use std::{
    num::NonZeroU32,
    sync::{Arc, Mutex},
};

#[async_trait::async_trait]
impl gateway_admin::ports::plugin_resources::PluginResourceStore for TestPluginPorts {
    async fn list_provider_accounts(
        &self,
        _: &PluginResourceOwner,
    ) -> AdminStoreResult<Vec<ProviderAccount>> {
        unreachable!("resource port is not used by this fixture")
    }

    async fn save_provider_account(
        &self,
        owner: &PluginResourceOwner,
        command: SaveProviderAccount,
        _: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ProviderAccount>> {
        use secrecy::ExposeSecret;
        assert_eq!(owner.instance_id, "owned");
        assert!(
            command
                .credential
                .as_ref()
                .is_some_and(|value| value.expose_secret() == DEVICE_CREDENTIAL)
        );
        Ok(ResourceMutation {
            revision: Some(Revision::new(28).unwrap()),
            value: ProviderAccount {
                account_id: "acct_a".into(),
                credential_revision: 1,
                revision: 28,
                group_ids: vec![],
                authentication_kind: command.authentication_kind,
                resource_key: command.resource_key,
                name: command.name,
                enabled: command.enabled,
                max_concurrency: command.max_concurrency,
                requests_per_minute: command.requests_per_minute,
                proxy_id: command.proxy_id,
                expires_at_ms: command.expires_at_ms,
                unavailable_until_ms: command.unavailable_until_ms,
            },
        })
    }

    async fn delete_provider_account(
        &self,
        _: &PluginResourceOwner,
        _: DeleteProviderAccount,
        _: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<()>> {
        unreachable!("resource port is not used by this fixture")
    }

    async fn provider_credential(
        &self,
        _: &PluginResourceOwner,
        _: ProviderCredentialRequest,
    ) -> AdminStoreResult<ProviderCredential> {
        unreachable!("resource port is not used by this fixture")
    }

    async fn list_provider_groups(
        &self,
        _: &PluginResourceOwner,
    ) -> AdminStoreResult<Vec<ProviderGroup>> {
        unreachable!("resource port is not used by this fixture")
    }

    async fn change_provider_groups(
        &self,
        _: &PluginResourceOwner,
        _: ChangeProviderGroups,
        _: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ProviderAccount>> {
        unreachable!("resource port is not used by this fixture")
    }

    async fn authorize_provider_execution(
        &self,
        owner: &PluginResourceOwner,
        check: &ProviderExecutionCheck,
    ) -> AdminStoreResult<()> {
        if owner.instance_id != "owned" || check.credential_revision != 4 {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Conflict,
                "provider",
                "revoked",
            ));
        }
        Ok(())
    }

    async fn endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
    ) -> AdminStoreResult<Option<EndpointAccountBinding>> {
        assert_eq!(owner.instance_id, "owned");
        assert_eq!((key_id, task), ("key_a", "task_a"));
        Ok(Some(EndpointAccountBinding {
            account_id: "acct_sample".into(),
            version: 11,
        }))
    }

    async fn bind_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        account_id: &str,
        ttl_seconds: NonZeroU32,
    ) -> AdminStoreResult<()> {
        assert_eq!(owner.instance_id, "owned");
        assert_eq!((key_id, account_id), ("key_a", "acct_sample"));
        assert!(matches!(
            (task, ttl_seconds.get()),
            ("minimum", 1) | ("maximum", u32::MAX) | ("task_a", 300)
        ));
        Ok(())
    }

    async fn release_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        binding: &EndpointAccountBinding,
    ) -> AdminStoreResult<()> {
        assert_eq!(owner.instance_id, "owned");
        assert_eq!((key_id, task), ("key_a", "task_a"));
        assert_eq!(binding.account_id, "acct_sample");
        assert_eq!(binding.version, 11);
        Ok(())
    }

    async fn provider_models(
        &self,
        owner: &PluginResourceOwner,
    ) -> AdminStoreResult<ProviderCatalog> {
        assert_eq!(owner.instance_id, "owned");
        Ok(ProviderCatalog::default())
    }

    async fn publish_provider_models(
        &self,
        owner: &PluginResourceOwner,
        command: PublishProviderModels,
        context: &MutationContext,
    ) -> AdminStoreResult<ResourceMutation<ProviderCatalog>> {
        assert_eq!(owner.instance_id, "owned");
        assert_eq!(context.request_id, "manage");
        if command.expected_revision > 0 {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::StaleRevision,
                "provider",
                "catalog changed",
            ));
        }
        Ok(ResourceMutation {
            revision: Some(Revision::new(27).unwrap()),
            value: ProviderCatalog {
                revision: 1,
                models: command.models,
            },
        })
    }

    async fn ensure_group(
        &self,
        _: &gateway_admin::model::plugin_resources::PluginResourceOwner,
        _: String,
        _: gateway_admin::model::account_groups::NewAccountGroup,
        _: &gateway_admin::model::MutationContext,
    ) -> gateway_admin::ports::store::AdminStoreResult<
        gateway_admin::model::plugin_resources::ResourceMutation<
            gateway_admin::model::plugin_resources::ManagedResource,
        >,
    > {
        unreachable!("resource port is not used by this fixture")
    }
    async fn ensure_key(
        &self,
        _: &gateway_admin::model::plugin_resources::PluginResourceOwner,
        _: String,
        _: Vec<String>,
        _: gateway_admin::model::client_keys::NewClientKey,
        _: &gateway_admin::model::MutationContext,
    ) -> gateway_admin::ports::store::AdminStoreResult<
        gateway_admin::model::plugin_resources::ResourceMutation<
            gateway_admin::model::plugin_resources::ManagedResource,
        >,
    > {
        unreachable!("resource port is not used by this fixture")
    }
    async fn change_members(
        &self,
        _: &gateway_admin::model::plugin_resources::PluginResourceOwner,
        _: gateway_admin::model::plugin_resources::GroupMembersChange,
        _: &gateway_admin::model::MutationContext,
    ) -> gateway_admin::ports::store::AdminStoreResult<
        gateway_admin::model::plugin_resources::ResourceMutation<
            gateway_admin::model::plugin_resources::GroupMembersChanged,
        >,
    > {
        unreachable!("resource port is not used by this fixture")
    }
}

#[derive(Default)]
struct Published(Mutex<Vec<u64>>);

impl SnapshotControl for Published {
    fn publish_committed(&self, revision: ConfigRevision) -> futures::future::BoxFuture<'_, ()> {
        Box::pin(async move {
            self.0.lock().unwrap().push(revision.get());
        })
    }
}

fn owner() -> PluginResourceOwner {
    PluginResourceOwner {
        instance_id: "owned".into(),
        artifact_sha256: "a".repeat(64),
        revision: Revision::new(2).unwrap(),
    }
}

fn mutation() -> MutationContext {
    MutationContext {
        actor: MutationActor::System,
        request_id: "manage".into(),
    }
}

#[tokio::test]
async fn explicit_empty_catalog_replaces_registration_and_only_commits_trigger_publication() {
    let published = Arc::new(Published::default());
    let access = initialize_plugin_resources(Arc::new(TestPluginPorts), published.clone());
    let initial = access.provider_models(&owner()).await.unwrap();
    assert_eq!(initial.revision, 0);
    let changed = access
        .publish_provider_models(
            &owner(),
            PublishProviderModels {
                expected_revision: initial.revision,
                models: vec![],
            },
            &mutation(),
        )
        .await
        .unwrap();
    assert_eq!(changed.revision, 1);
    assert!(changed.models.is_empty());
    let conflict = access
        .publish_provider_models(
            &owner(),
            PublishProviderModels {
                expected_revision: 3,
                models: vec![],
            },
            &mutation(),
        )
        .await
        .unwrap_err();
    assert_eq!(conflict.kind(), AdminErrorKind::Conflict);
    assert_eq!(*published.0.lock().unwrap(), [27]);
}

#[tokio::test]
async fn repeated_model_names_or_account_ids_do_not_reach_catalog_storage() {
    let access =
        initialize_plugin_resources(Arc::new(TestPluginPorts), Arc::new(super::NoopSnapshot));
    let mut model = ProviderModel {
        id: "chat".into(),
        upstream_model: "chat-v2".into(),
        account_ids: vec!["acct_a".into()],
        definition: serde_json::json!({}),
    };
    let duplicate_name = vec![model.clone(), model.clone()];
    model.account_ids.push("acct_a".into());
    for models in [duplicate_name, vec![model]] {
        let error = access
            .publish_provider_models(
                &owner(),
                PublishProviderModels {
                    expected_revision: 0,
                    models,
                },
                &mutation(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), AdminErrorKind::Invalid);
    }
}

const DEVICE_CREDENTIAL: &str =
    r#"{"schema_version":7,"material":{"device":"fixture","slots":[3,4]}}"#;

fn save_account() -> SaveProviderAccount {
    SaveProviderAccount {
        resource_key: "primary".into(),
        name: "A".into(),
        enabled: true,
        authentication_kind: "Vendor.Device:v2".into(),
        max_concurrency: 1,
        requests_per_minute: 0,
        proxy_id: None,
        expires_at_ms: None,
        unavailable_until_ms: None,
        expected_revision: None,
        credential: None,
    }
}

#[tokio::test]
async fn account_save_forwards_plugin_defined_authentication_and_opaque_material() {
    let published = Arc::new(Published::default());
    let access = initialize_plugin_resources(Arc::new(TestPluginPorts), published.clone());
    let command = SaveProviderAccount {
        credential: Some(DEVICE_CREDENTIAL.into()),
        ..save_account()
    };
    let saved = access
        .save_provider_account(&owner(), command, &mutation())
        .await
        .unwrap();
    assert_eq!(saved.authentication_kind, "Vendor.Device:v2");
    assert_eq!(*published.0.lock().unwrap(), [28]);
}

#[tokio::test]
async fn malformed_account_changes_are_rejected_before_any_mutation() {
    let access =
        initialize_plugin_resources(Arc::new(TestPluginPorts), Arc::new(super::NoopSnapshot));
    for change in [
        save_account(),
        SaveProviderAccount {
            expected_revision: Some(2),
            authentication_kind: "   ".into(),
            ..save_account()
        },
        SaveProviderAccount {
            expected_revision: Some(2),
            name: "x".repeat(513),
            ..save_account()
        },
        SaveProviderAccount {
            expected_revision: Some(2),
            resource_key: "other/id".into(),
            ..save_account()
        },
        SaveProviderAccount {
            expected_revision: Some(2),
            expires_at_ms: Some(i64::MAX),
            ..save_account()
        },
    ] {
        assert_eq!(
            access
                .save_provider_account(&owner(), change, &mutation())
                .await
                .unwrap_err()
                .kind(),
            AdminErrorKind::Invalid
        );
    }
    let group = "grp_12345678901234567890123456789012".to_owned();
    let change = ChangeProviderGroups {
        account_id: "acct_a".into(),
        expected_revision: 1,
        group_ids: vec![group.clone(), group],
    };
    assert_eq!(
        access
            .change_provider_groups(&owner(), change, &mutation())
            .await
            .unwrap_err()
            .kind(),
        AdminErrorKind::Invalid
    );
    let deletion = DeleteProviderAccount {
        account_id: "acct_a".into(),
        expected_revision: 0,
    };
    assert_eq!(
        access
            .delete_provider_account(&owner(), deletion, &mutation())
            .await
            .unwrap_err()
            .kind(),
        AdminErrorKind::Invalid
    );
}

#[tokio::test]
async fn execution_requires_an_authorized_group_and_current_credentials() {
    let access =
        initialize_plugin_resources(Arc::new(TestPluginPorts), Arc::new(super::NoopSnapshot));
    let mut check = ProviderExecutionCheck {
        account_id: "acct_a".into(),
        credential_revision: 4,
        client_key_id: "key_a".into(),
        account_revision: 8,
        model_id: Some("chat-v2".into()),
        provider_id: "p-team-a".into(),
        group_ids: vec![],
        catalog_revision: 2,
        proxy_id: None,
    };
    assert_eq!(
        access
            .authorize_provider_execution(&owner(), &check)
            .await
            .unwrap_err()
            .kind(),
        AdminErrorKind::Invalid
    );
    check
        .group_ids
        .push("grp_12345678901234567890123456789012".into());
    access
        .authorize_provider_execution(&owner(), &check)
        .await
        .unwrap();
    check.model_id = Some(String::new());
    assert_eq!(
        access
            .authorize_provider_execution(&owner(), &check)
            .await
            .unwrap_err()
            .kind(),
        AdminErrorKind::Invalid
    );
    check.model_id = None;
    access
        .authorize_provider_execution(&owner(), &check)
        .await
        .unwrap();
    check.credential_revision = 3;
    assert_eq!(
        access
            .authorize_provider_execution(&owner(), &check)
            .await
            .unwrap_err()
            .kind(),
        AdminErrorKind::Conflict
    );
}

#[tokio::test]
async fn endpoint_tasks_validate_identity_and_forward_the_original_binding() {
    let access =
        initialize_plugin_resources(Arc::new(TestPluginPorts), Arc::new(super::NoopSnapshot));
    let id = owner();
    for (key, task) in [("", "task_a"), ("key_a", "   "), ("key_a", "task\n")] {
        assert_eq!(
            access
                .endpoint_account(&id, key, task)
                .await
                .unwrap_err()
                .kind(),
            AdminErrorKind::Invalid
        );
        assert_eq!(
            access
                .bind_endpoint_account(&id, key, task, "acct_sample", 300)
                .await
                .unwrap_err()
                .kind(),
            AdminErrorKind::Invalid
        );
    }
    assert_eq!(
        access
            .bind_endpoint_account(&id, "key_a", "task_a", "", 300)
            .await
            .unwrap_err()
            .kind(),
        AdminErrorKind::Invalid
    );
    for ttl in [0, u64::from(u32::MAX) + 1, u64::MAX] {
        assert_eq!(
            access
                .bind_endpoint_account(&id, "key_a", "task_a", "acct_sample", ttl)
                .await
                .unwrap_err()
                .kind(),
            AdminErrorKind::Invalid
        );
    }
    for (task, ttl) in [
        ("minimum", 1),
        ("maximum", u64::from(u32::MAX)),
        ("task_a", 300),
    ] {
        access
            .bind_endpoint_account(&id, "key_a", task, "acct_sample", ttl)
            .await
            .unwrap();
    }
    let binding = access
        .endpoint_account(&id, "key_a", "task_a")
        .await
        .unwrap()
        .unwrap();
    access
        .release_endpoint_account(&id, "key_a", "task_a", &binding)
        .await
        .unwrap();
}
