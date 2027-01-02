//! Client Key 管理、预算变更与存储调用的用例测试

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Utc;
use gateway_core::policy::{ClientApiKeyId, PlaintextClientApiKey, RateLimits};

use gateway_admin::{
    model::{
        AdminErrorKind, BatchResult, MutationActor, MutationContext, PageSize, Revision,
        client_keys::{
            ClientKeyCursor, ClientKeyCursorValue, ClientKeyListQuery, ClientKeyOptionsPage,
            ClientKeyOptionsQuery, ClientKeyPage, ClientKeyPageSize, ClientKeyRecord,
            ClientKeySecret, ClientKeySort, ClientKeySortField, CreateClientKey, DeleteClientKey,
            NewClientKey, SetClientKeyEnabled, SortDirection, UpdateClientKey,
        },
        plugin_client_keys::{
            PluginClientKey, PluginClientKeyCursor, PluginClientKeyListQuery, PluginClientKeyPage,
        },
    },
    ports::provider::{ProviderAdmin, ProviderAdminRegistry},
    ports::store::{
        AdminStoreError, AdminStoreErrorKind, AdminStoreResult, ClientKeyStore, DeleteResults,
        PLUGIN_OWNERSHIP,
    },
};

#[derive(Default)]
struct TestClientKeyStore {
    profiles: Mutex<gateway_admin::model::client_keys::ProviderRequestProfileOverrides>,
    plaintexts: Mutex<Vec<String>>,
    list_queries: Mutex<Vec<ClientKeyListQuery>>,
    list_response: Mutex<Option<ClientKeyPage>>,
    create_error: Option<AdminStoreErrorKind>,
    update_error: Option<AdminStoreErrorKind>,
    deletion_batch_sizes: Mutex<Vec<usize>>,
    published: Mutex<Vec<u64>>,
    resets: Mutex<Vec<gateway_admin::model::client_keys::ResetClientKeyBudget>>,
}

#[async_trait]
impl ClientKeyStore for TestClientKeyStore {
    async fn budget_reference_accounts(
        &self,
        _: &gateway_core::policy::ClientApiKeyId,
        _: &str,
        _: &str,
    ) -> gateway_admin::ports::store::AdminStoreResult<
        gateway_admin::model::client_keys::BudgetReferenceAccountPage,
    > {
        Err(unused())
    }

    async fn batch_update_client_keys(
        &self,
        _: gateway_admin::model::client_keys::BatchUpdateClientKeys,
        merge_profiles: gateway_admin::ports::store::BatchClientKeyProfileMerger,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        merge_profiles(&mut self.profiles.lock().unwrap())?;
        Ok(Revision::new(2).unwrap())
    }

    async fn client_key_budget_window(
        &self,
        _: &gateway_core::policy::ClientApiKeyId,
        _: gateway_admin::model::client_keys::ClientKeyBudgetWindowPeriod,
    ) -> gateway_admin::ports::store::AdminStoreResult<
        gateway_admin::model::client_keys::ClientKeyBudgetWindow,
    > {
        Err(gateway_admin::ports::store::AdminStoreError::new(
            gateway_admin::ports::store::AdminStoreErrorKind::Unavailable,
            "client key",
            "unused budget window",
        ))
    }
    async fn set_client_key_budget_window(
        &self,
        _: gateway_admin::model::client_keys::SetClientKeyBudgetWindow,
        _: gateway_admin::model::client_keys::ClientKeyBudgetMutationOrigin,
        _: &MutationContext,
    ) -> gateway_admin::ports::store::AdminStoreResult<u64> {
        Err(gateway_admin::ports::store::AdminStoreError::new(
            gateway_admin::ports::store::AdminStoreErrorKind::Unavailable,
            "client key",
            "unused budget window",
        ))
    }

    async fn update_client_key_budget_limits(
        &self,
        _: gateway_admin::model::client_keys::UpdateClientKeyBudgetLimits,
        _: gateway_admin::model::client_keys::ClientKeyBudgetMutationOrigin,
        _: &MutationContext,
    ) -> AdminStoreResult<Option<Revision>> {
        Err(unused())
    }

    async fn reset_client_key_budget(
        &self,
        command: gateway_admin::model::client_keys::ResetClientKeyBudget,
        _: gateway_admin::model::client_keys::ClientKeyBudgetMutationOrigin,
        _: &MutationContext,
    ) -> AdminStoreResult<()> {
        self.resets.lock().unwrap().push(command);
        Ok(())
    }

    async fn client_key_budget(
        &self,
        id: &gateway_core::policy::ClientApiKeyId,
    ) -> AdminStoreResult<Option<gateway_core::engine::budget::ClientBudgetStatus>> {
        self.get_client_key(id)
            .await
            .map(|key| key.map(|row| row.budget))
    }

    async fn get_client_key(
        &self,
        _: &ClientApiKeyId,
    ) -> AdminStoreResult<Option<ClientKeyRecord>> {
        Err(unused())
    }

    async fn list_client_key_options(
        &self,
        _: ClientKeyOptionsQuery,
    ) -> AdminStoreResult<ClientKeyOptionsPage> {
        Err(unused())
    }

    async fn list_client_keys(&self, query: ClientKeyListQuery) -> AdminStoreResult<ClientKeyPage> {
        self.list_queries.lock().unwrap().push(query.clone());
        if let Some(page) = self.list_response.lock().unwrap().clone() {
            return Ok(page);
        }
        assert_eq!(query.page_size.get(), u16::MAX);
        Ok(ClientKeyPage {
            config_revision: Revision::new(1).expect("revision"),
            items: Vec::new(),
            total: 0,
            next_cursor: None,
        })
    }

    async fn reveal_client_key(
        &self,
        _: &ClientApiKeyId,
    ) -> AdminStoreResult<Option<ClientKeySecret>> {
        Err(unused())
    }

    async fn create_client_key(
        &self,
        key: NewClientKey,
        _: &MutationContext,
    ) -> AdminStoreResult<(Revision, ClientKeyRecord)> {
        if let Some(kind) = self.create_error {
            return Err(AdminStoreError::new(
                kind,
                "client key",
                "test create failure",
            ));
        }
        self.plaintexts.lock().unwrap().push(key.plaintext);
        let record = ClientKeyRecord {
            validity: Default::default(),
            peer_sharing: key.peer_sharing,
            request_profile_overrides: Default::default(),
            id: key.id,
            name: key.name,
            label: key.label,
            groups: Vec::new(),
            provider_kinds: Vec::new(),
            prefix: String::new(),
            enabled: true,
            limits: key.limits,
            budget: Default::default(),
            last_used_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        Ok((Revision::new(2).unwrap(), record))
    }

    async fn update_client_key(
        &self,
        _: UpdateClientKey,
        _: &MutationContext,
    ) -> AdminStoreResult<(Revision, ClientKeyRecord)> {
        if let Some(kind) = self.update_error {
            return Err(AdminStoreError::new(
                kind,
                "client key",
                "test update failure",
            ));
        }
        Err(unused())
    }

    async fn set_client_key_enabled(
        &self,
        _: SetClientKeyEnabled,
        _: &MutationContext,
    ) -> AdminStoreResult<(Revision, ClientKeyRecord)> {
        Err(unused())
    }

    async fn delete_client_keys(
        &self,
        commands: Vec<DeleteClientKey>,
        _: &MutationContext,
    ) -> AdminStoreResult<DeleteResults> {
        self.deletion_batch_sizes
            .lock()
            .unwrap()
            .push(commands.len());
        let revision = Revision::new(2).unwrap();
        let mut results = Vec::with_capacity(commands.len());
        for command in &commands {
            if command.id.as_str() == "key_existing" {
                results.push(BatchResult::Completed(Err(AdminStoreError::new(
                    AdminStoreErrorKind::Conflict,
                    PLUGIN_OWNERSHIP,
                    "private binding",
                ))));
                results.resize_with(commands.len(), || BatchResult::Skipped);
                break;
            }
            results.push(BatchResult::Completed(Ok(revision)));
        }
        Ok(results)
    }
}

impl gateway_core::runtime::SnapshotControl for TestClientKeyStore {
    fn publish_committed(
        &self,
        revision: gateway_core::routing::ConfigRevision,
    ) -> futures::future::BoxFuture<'_, ()> {
        Box::pin(async move { self.published.lock().unwrap().push(revision.get()) })
    }
}

#[tokio::test]
async fn batch_delete_checks_size_before_one_store_call_and_publishes_one_shared_revision() {
    let store = Arc::new(TestClientKeyStore::default());
    let services = super::AdminHarness::new()
        .client_keys(store.clone())
        .snapshot(store.clone())
        .build()
        .await;
    let commands = |count| {
        (0..count)
            .map(|i| DeleteClientKey {
                id: ClientApiKeyId::new(format!("key_{i}")).unwrap(),
            })
            .collect()
    };
    let error = services
        .client_keys()
        .delete_batch(&mutation_context(), commands(1001))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminErrorKind::Invalid);
    assert!(store.deletion_batch_sizes.lock().unwrap().is_empty());
    assert!(store.published.lock().unwrap().is_empty());

    let results = services
        .client_keys()
        .delete_batch(&mutation_context(), commands(1000))
        .await
        .unwrap();
    assert_eq!(results.len(), 1000);
    assert!(results.iter().all(
        |result| matches!(result, BatchResult::Completed(Ok(revision)) if revision.get() == 2)
    ));
    assert_eq!(*store.deletion_batch_sizes.lock().unwrap(), [1000]);
    assert_eq!(*store.published.lock().unwrap(), [2]);
}

#[tokio::test]
async fn key_delete_conflict_reports_occupancy_without_disclosing_dependencies() {
    let store = Arc::new(TestClientKeyStore::default());
    let services = super::AdminHarness::new()
        .client_keys(store.clone())
        .snapshot(store.clone())
        .build()
        .await;
    let results = services
        .client_keys()
        .delete_batch(
            &mutation_context(),
            vec![DeleteClientKey {
                id: ClientApiKeyId::new("key_existing").unwrap(),
            }],
        )
        .await
        .unwrap();
    assert!(store.published.lock().unwrap().is_empty());
    let [BatchResult::Completed(Err(error))] = results.as_slice() else {
        panic!("expected one rejected deletion");
    };
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    assert_eq!(error.problem().type_uri, "/problems/key/plugin-managed");
    assert!(
        !serde_json::to_string(error.problem())
            .unwrap()
            .contains("private binding")
    );
}

#[tokio::test]
async fn batch_keys_reject_empty_changes_duplicate_targets_and_unsupported_seeds() {
    use gateway_admin::model::client_keys::BatchUpdateClientKeys;
    let services = super::AdminHarness::new()
        .client_keys(Arc::new(TestClientKeyStore::default()))
        .build()
        .await;
    let id = ClientApiKeyId::new("key_a").unwrap();
    for patch in [
        BatchUpdateClientKeys {
            ids: vec![id.clone()],
            ..Default::default()
        },
        BatchUpdateClientKeys {
            ids: vec![id.clone()],
            installation_seed: Some(uuid::Uuid::new_v4()),
            ..Default::default()
        },
        BatchUpdateClientKeys {
            ids: vec![id.clone(), id],
            enabled: Some(false),
            ..Default::default()
        },
    ] {
        let error = services
            .client_keys()
            .batch_update(&mutation_context(), patch)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), AdminErrorKind::Invalid);
    }
}

fn seed_provider(kind: &str) -> Arc<dyn ProviderAdmin> {
    Arc::new(super::UnavailableProvider {
        installation_seed: true,
        ..super::UnavailableProvider::new(kind)
    })
}

#[test]
fn installation_seed_cannot_have_two_registered_owners() {
    let error = ProviderAdminRegistry::new([seed_provider("first"), seed_provider("second")])
        .err()
        .expect("ambiguous installation seed");
    assert_eq!(error.kind(), super::ProviderAdminErrorKind::Conflict);
}

#[tokio::test]
async fn batch_seed_only_updates_the_registered_owner_even_with_openai_present() {
    use gateway_admin::model::client_keys::BatchUpdateClientKeys;
    use gateway_core::{account::OpaqueProviderData, routing::ProviderKind};

    let store = Arc::new(TestClientKeyStore::default());
    let services = super::AdminHarness::new()
        .client_keys(store.clone())
        .provider(seed_provider("fixture"))
        .build()
        .await;
    let owner = ProviderKind::new("fixture").unwrap();
    let other = ProviderKind::new("openai").unwrap();
    let existing = OpaqueProviderData::new(
        [("keep".into(), serde_json::json!(true))]
            .into_iter()
            .collect(),
    );
    *store.profiles.lock().unwrap() = [
        (owner.clone(), existing.clone()),
        (other.clone(), existing.clone()),
    ]
    .into();
    let seed = uuid::Uuid::new_v4();
    services
        .client_keys()
        .batch_update(
            &mutation_context(),
            BatchUpdateClientKeys {
                ids: vec![ClientApiKeyId::new("key_a").unwrap()],
                installation_seed: Some(seed),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let profiles = store.profiles.lock().unwrap();
    assert_eq!(profiles[&other], existing);
    let fields = profiles[&owner].expose_to_provider();
    assert_eq!(fields["keep"], true);
    assert_eq!(fields["fixtureSeed"], seed.to_string());
}

#[tokio::test]
async fn reset_budget_forwards_scope_and_returns_only_key_identity() {
    use gateway_admin::model::client_keys::{ClientKeyBudgetPeriod, ResetClientKeyBudget};
    let store = Arc::new(TestClientKeyStore::default());
    let services = super::AdminHarness::new()
        .client_keys(store.clone())
        .build()
        .await;
    let command = ResetClientKeyBudget {
        id: ClientApiKeyId::new("key_reset").unwrap(),
        period: ClientKeyBudgetPeriod::Weekly,
    };
    let result = services
        .client_keys()
        .reset_budget(
            &mutation_context(),
            command.clone(),
            gateway_admin::model::client_keys::ClientKeyBudgetMutationOrigin::Admin,
        )
        .await
        .unwrap();
    assert_eq!(result, command.id);
    assert_eq!(*store.resets.lock().unwrap(), vec![command]);
}

#[tokio::test]
async fn client_key_cursor_should_reject_value_that_does_not_match_sort() {
    let services = super::AdminHarness::new()
        .client_keys(Arc::new(TestClientKeyStore::default()))
        .build()
        .await;
    let sort = ClientKeySort {
        field: ClientKeySortField::Name,
        direction: SortDirection::Asc,
    };
    let error = services
        .client_keys()
        .list(ClientKeyListQuery {
            cursor: Some(ClientKeyCursor {
                sort,
                value: ClientKeyCursorValue::Enabled(true),
                id: ClientApiKeyId::new("key_cursor").expect("key ID"),
            }),
            page_size: ClientKeyPageSize::new(50).expect("page size"),
            search: None,
            sort,
        })
        .await
        .expect_err("mismatched cursor must fail");

    assert_eq!(error.kind(), AdminErrorKind::Invalid);
}

#[tokio::test]
async fn client_key_list_should_forward_the_full_nonzero_u16_page_size() {
    let services = super::AdminHarness::new()
        .client_keys(Arc::new(TestClientKeyStore::default()))
        .build()
        .await;
    let page = services
        .client_keys()
        .list(ClientKeyListQuery {
            cursor: None,
            page_size: ClientKeyPageSize::new(u16::MAX).expect("maximum page size"),
            search: None,
            sort: ClientKeySort {
                field: ClientKeySortField::CreatedAt,
                direction: SortDirection::Desc,
            },
        })
        .await
        .expect("maximum page size should reach store");

    assert_eq!(page.total, 0);
}

#[tokio::test]
async fn plugin_client_key_list_projects_only_public_identity_and_uses_stable_name_cursor() {
    let now = Utc::now();
    let key_id = ClientApiKeyId::new("key_public").expect("key ID");
    let next_id = ClientApiKeyId::new("key_next").expect("next key ID");
    let sort = ClientKeySort {
        field: ClientKeySortField::Name,
        direction: SortDirection::Asc,
    };
    let store = Arc::new(TestClientKeyStore {
        list_response: Mutex::new(Some(ClientKeyPage {
            config_revision: Revision::new(7).expect("revision"),
            items: vec![ClientKeyRecord {
                validity: Default::default(),
                peer_sharing: Default::default(),
                request_profile_overrides: Default::default(),
                id: key_id.clone(),
                name: "Public identity".to_owned(),
                label: Some("private management label".to_owned()),
                groups: Vec::new(),
                provider_kinds: Vec::new(),
                prefix: "sk_must_not_escape".to_owned(),
                enabled: true,
                limits: RateLimits::unlimited(),
                budget: Default::default(),
                last_used_at: Some(now),
                created_at: now,
                updated_at: now,
            }],
            total: 1,
            next_cursor: Some(ClientKeyCursor {
                sort,
                value: ClientKeyCursorValue::Name("Public identity".to_owned()),
                id: next_id.clone(),
            }),
        })),
        ..Default::default()
    });
    let providers = ProviderAdminRegistry::new(Vec::<Arc<dyn ProviderAdmin>>::new())
        .expect("empty provider registry");
    let access = gateway_admin::initialize_plugin_client_keys(
        providers,
        store.clone(),
        Arc::new(super::NoopSnapshot),
    );
    let input_cursor = PluginClientKeyCursor {
        name: "Before".to_owned(),
        id: ClientApiKeyId::new("key_before").expect("cursor key ID"),
    };

    let page = access
        .list(PluginClientKeyListQuery {
            cursor: Some(input_cursor.clone()),
            limit: PageSize::new(25).expect("page size"),
        })
        .await
        .expect("list plugin client keys");

    assert_eq!(
        page,
        PluginClientKeyPage {
            items: vec![PluginClientKey {
                id: key_id,
                name: "Public identity".to_owned(),
                enabled: true,
            }],
            next_cursor: Some(PluginClientKeyCursor {
                name: "Public identity".to_owned(),
                id: next_id,
            }),
        }
    );
    assert_eq!(
        *store.list_queries.lock().unwrap(),
        vec![ClientKeyListQuery {
            cursor: Some(ClientKeyCursor {
                sort,
                value: ClientKeyCursorValue::Name(input_cursor.name),
                id: input_cursor.id,
            }),
            page_size: ClientKeyPageSize::new(25).expect("page size"),
            search: None,
            sort,
        }]
    );
}

#[tokio::test]
async fn create_preserves_migrated_keys_and_keeps_default_generation() {
    let store = Arc::new(TestClientKeyStore::default());
    let services = super::AdminHarness::new()
        .client_keys(store.clone())
        .build()
        .await;
    for value in [Some("q".to_owned()), Some("legacy+/=:!".repeat(1024)), None] {
        let created = services
            .client_keys()
            .create(&mutation_context(), create_command(value.as_deref()))
            .await
            .unwrap();
        let plaintext = created.secret.expose_for_response();
        assert_eq!(store.plaintexts.lock().unwrap().last().unwrap(), plaintext);
        if let Some(value) = value {
            assert_eq!(plaintext, value);
        } else {
            assert!(plaintext.starts_with("sk_"));
            assert_eq!(plaintext.len(), 46);
        }
    }
}

#[tokio::test]
async fn duplicate_keys_return_actionable_conflicts_without_disclosing_the_key() {
    let services = super::AdminHarness::new()
        .client_keys(Arc::new(TestClientKeyStore {
            create_error: Some(AdminStoreErrorKind::Conflict),
            ..Default::default()
        }))
        .build()
        .await;
    let key = "legacy-duplicate-must-stay-private";
    let error = services
        .client_keys()
        .create(&mutation_context(), create_command(Some(key)))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    assert_eq!(error.problem().type_uri, "/problems/key/already-exists");
    assert!(!format!("{error:?}").contains(key));
}

#[tokio::test]
async fn duplicate_names_report_the_same_actionable_conflict_on_create_and_update() {
    let services = super::AdminHarness::new()
        .client_keys(Arc::new(TestClientKeyStore {
            create_error: Some(AdminStoreErrorKind::DuplicateName),
            update_error: Some(AdminStoreErrorKind::DuplicateName),
            ..Default::default()
        }))
        .build()
        .await;
    let created = services
        .client_keys()
        .create(&mutation_context(), create_command(None))
        .await
        .unwrap_err();
    let updated = services
        .client_keys()
        .update(
            &mutation_context(),
            UpdateClientKey {
                validity: Default::default(),
                peer_sharing: None,
                request_profile_override_updates: Default::default(),
                id: ClientApiKeyId::new("key_existing").unwrap(),
                name: "Migration".to_owned(),
                label: None,
                group_ids: Vec::new(),
                limits: RateLimits::unlimited(),
                daily_limit_usd: None,
                weekly_limit_usd: None,
            },
        )
        .await
        .unwrap_err();
    for error in [created, updated] {
        assert_eq!(error.kind(), AdminErrorKind::Conflict);
        assert_eq!(error.problem().type_uri, "/problems/common/duplicate-name");
    }
}

fn create_command(key: Option<&str>) -> CreateClientKey {
    CreateClientKey {
        validity: Default::default(),
        peer_sharing: Default::default(),
        request_profile_overrides: Default::default(),
        custom_key: key.map(|value| PlaintextClientApiKey::new(value).unwrap()),
        name: "Migration".to_owned(),
        label: None,
        group_ids: Vec::new(),
        limits: RateLimits::unlimited(),
        budget: Default::default(),
    }
}

#[tokio::test]
async fn peer_sharing_requires_explicit_groups_and_independent_plan_authorization_before_writing() {
    use gateway_core::policy::ClientPeerSharing;
    let store = Arc::new(TestClientKeyStore::default());
    let services = super::AdminHarness::new()
        .client_keys(store.clone())
        .build()
        .await;
    for sharing in [
        ClientPeerSharing {
            enabled: true,
            ..Default::default()
        },
        ClientPeerSharing {
            share_plans: true,
            ..Default::default()
        },
    ] {
        let mut command = create_command(None);
        command.peer_sharing = sharing;
        let error = services
            .client_keys()
            .create(&mutation_context(), command)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), AdminErrorKind::Invalid);
    }
    assert!(store.plaintexts.lock().unwrap().is_empty());
    let mut command = create_command(None);
    command.peer_sharing = ClientPeerSharing {
        enabled: true,
        share_pool: true,
        share_quota: true,
        share_plans: true,
    };
    command.group_ids.push(
        gateway_core::routing::AccountGroupId::new(format!("grp_{}", "1".repeat(32))).unwrap(),
    );
    let expected = command.peer_sharing;
    let result = services
        .client_keys()
        .create(&mutation_context(), command)
        .await
        .unwrap();
    assert_eq!(result.secret.record.peer_sharing, expected);
}

fn mutation_context() -> MutationContext {
    MutationContext {
        actor: MutationActor::System,
        request_id: "custom-key-test".to_owned(),
    }
}

fn unused() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Unavailable,
        "client key",
        "unused in this test",
    )
}

#[tokio::test]
async fn duplicate_group_ids_are_rejected_before_key_creation_or_update() {
    let store = Arc::new(TestClientKeyStore::default());
    let services = super::AdminHarness::new()
        .client_keys(store.clone())
        .build()
        .await;
    let group =
        gateway_core::routing::AccountGroupId::new("grp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
    let mut command = create_command(None);
    command.group_ids = vec![group.clone(), group.clone()];
    let created = services
        .client_keys()
        .create(&mutation_context(), command)
        .await
        .unwrap_err();
    let updated = services
        .client_keys()
        .update(
            &mutation_context(),
            UpdateClientKey {
                validity: Default::default(),
                peer_sharing: None,
                request_profile_override_updates: Default::default(),
                id: ClientApiKeyId::new("key_existing").unwrap(),
                name: "Migration".to_owned(),
                label: None,
                group_ids: vec![group.clone(), group],
                limits: RateLimits::unlimited(),
                daily_limit_usd: None,
                weekly_limit_usd: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(created.kind(), AdminErrorKind::Invalid);
    assert_eq!(updated.kind(), AdminErrorKind::Invalid);
    assert!(store.plaintexts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn clearing_an_unregistered_provider_profile_is_rejected_before_writing() {
    let services = super::AdminHarness::new().build().await;
    let command = UpdateClientKey {
        validity: None,
        id: ClientApiKeyId::new("key_existing").unwrap(),
        name: "test".to_owned(),
        label: None,
        group_ids: Vec::new(),
        limits: RateLimits::unlimited(),
        daily_limit_usd: None,
        weekly_limit_usd: None,
        peer_sharing: None,
        request_profile_override_updates: [(
            gateway_core::routing::ProviderKind::new("unregistered").unwrap(),
            None,
        )]
        .into(),
    };
    assert_eq!(
        services
            .client_keys()
            .update(&mutation_context(), command)
            .await
            .unwrap_err()
            .kind(),
        AdminErrorKind::Invalid
    );
}
