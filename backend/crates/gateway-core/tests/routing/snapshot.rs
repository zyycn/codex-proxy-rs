//! 验证路由快照编译的模型别名、版本一致性与请求事实冻结

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::executor::block_on;
use futures::future::BoxFuture;

use gateway_core::account::FastMode;
use gateway_core::operation::OperationKind;
use gateway_core::policy::{ClientApiKeyId, PlaintextClientApiKey, RateLimits};
use gateway_core::routing::extensions::{
    ExtensionPreparationError, ExtensionPreparationPort, ExtensionSetId, ExtensionSetLease,
    ExtensionSetReference,
};
use gateway_core::routing::snapshot::{
    RuntimeSnapshotCompileError, RuntimeSnapshotCompiler, SnapshotAccountGroupFacts,
    SnapshotAccountGroupMemberFacts, SnapshotClientPolicyFacts, SnapshotFacts,
    SnapshotProviderAccountFacts, SnapshotStoreError, SnapshotStorePort,
};
use gateway_core::routing::{
    ConfigRevision, ContributedModel, ContributedModelAlias, ContributedProvider,
    ModelCapabilities, ModelPresentation, ProviderCatalogGeneration, ProviderCatalogPort,
    ProviderCatalogUnavailable, ProviderKind, ProviderModelCapabilities, PublicModelId,
    UpstreamModelId,
};
use gateway_core::settings::SettingsValues;

#[test]
fn native_search_helper_routes_only_to_each_authorized_accounts_own_target() {
    use gateway_core::{
        account::{AccountModelAccess, AccountModelAccessMode, ProviderAccountId},
        operation::{GenerateRequest, Operation, ProtocolPayload},
        routing::{
            AccountGroupId, ClientRoutingScope, FrozenAccountScope, ProviderModel, RoutingContext,
            RoutingGroupSnapshot, RuntimeAccount, RuntimeAccountDirectory, RuntimeSnapshot,
        },
        validation::RoutingError,
    };
    let provider = ProviderKind::new("alpha").unwrap();
    let helper = PublicModelId::new("search-helper").unwrap();
    let group = AccountGroupId::new(format!("grp_{:032x}", 1)).unwrap();
    let allow = |ids: &[&str]| {
        AccountModelAccess::new(
            AccountModelAccessMode::Allowlist,
            ids.iter().map(|id| (*id).to_owned()).collect(),
        )
        .unwrap()
    };
    let mut accounts = BTreeMap::new();
    let mut targets = BTreeMap::new();
    for (id, declared, allowed) in [
        ("acct_first", "search-a", "search-a"),
        ("acct_second", "search-b", "search-b"),
        ("acct_filtered", "search-a", "search-b"),
        ("acct_unlisted", "search-c", "search-c"),
    ] {
        let id = ProviderAccountId::new(id).unwrap();
        accounts.insert(
            id.clone(),
            RuntimeAccount::new(provider.clone(), [group.clone()].into())
                .with_model_access(allow(&[allowed])),
        );
        targets.insert(id, UpstreamModelId::new(declared).unwrap());
    }
    let scope = Arc::new(FrozenAccountScope::new(
        Arc::new(
            RuntimeAccountDirectory::new(accounts).with_group_model_access(
                [(group.clone(), allow(&["search-a", "search-b"]))].into(),
            ),
        ),
        ClientRoutingScope::restricted(
            vec![RoutingGroupSnapshot::new(group.clone(), "Group".into())],
            [group].into(),
            [provider.clone()].into(),
        )
        .unwrap(),
    ));
    let operation = Operation::Generate(
        GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                "genai",
                serde_json::json!({"tools":[{"googleSearch":{}}]})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap()
            .with_context(
                serde_json::json!({"stream":false})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .requiring_native_protocol(),
    );
    let route = |same_name_protocol, targets, scope| {
        let caps = || {
            ModelCapabilities::new([OperationKind::Generate].into(), None)
                .with_upstream_feature_validation()
        };
        let snapshot = RuntimeSnapshot::new(
            revision(1),
            SettingsValues::new(1, "smart", BTreeMap::new(), None, None),
            vec![provider.clone()],
            vec![
                ProviderModel::new(
                    provider.clone(),
                    UpstreamModelId::new("main").unwrap(),
                    caps()
                        .with_generation_protocol("genai")
                        .with_native_web_search_helper("search-helper", targets),
                ),
                ProviderModel::new(
                    provider.clone(),
                    UpstreamModelId::new("search-helper").unwrap(),
                    ModelCapabilities::from_operation_accounts(
                        [(
                            OperationKind::Generate,
                            [ProviderAccountId::new("acct_first").unwrap()].into(),
                        )]
                        .into(),
                        None,
                    )
                    .with_generation_protocol(same_name_protocol),
                ),
            ],
            vec![],
        )
        .unwrap();
        snapshot.plan(&helper, &operation, scope, &RoutingContext::default())
    };
    let plan = route("openai", targets.clone(), scope.clone()).unwrap();
    let assignments: Vec<_> = plan
        .candidates()
        .iter()
        .map(|candidate| {
            assert!(candidate.uses_dedicated_web_search());
            (
                candidate.upstream_model().unwrap().as_str(),
                candidate
                    .account_scope()
                    .allowed_account_ids()
                    .map(ProviderAccountId::as_str)
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        assignments,
        [
            ("search-a", vec!["acct_first"]),
            ("search-b", vec!["acct_second"])
        ]
    );
    let denied = Arc::new(scope.restricted_to(
        &Default::default(),
        &[ProviderAccountId::new("acct_unlisted").unwrap()].into(),
    ));
    assert!(matches!(
        route("openai", targets.clone(), denied),
        Err(RoutingError::GroupModelDenied)
    ));
    assert!(matches!(
        route("openai", BTreeMap::new(), scope.clone()),
        Err(RoutingError::WebSearchUnavailable)
    ));
    let second_only = Arc::new(scope.restricted_to(
        &Default::default(),
        &[ProviderAccountId::new("acct_second").unwrap()].into(),
    ));
    let next = route("genai", targets.clone(), second_only).unwrap();
    assert_eq!(
        next.candidates()[0].upstream_model().unwrap().as_str(),
        "search-b"
    );
    assert!(matches!(
        route("genai", targets, scope),
        Err(RoutingError::GroupModelDenied)
    ));
}

#[test]
fn reasoning_groups_resolve_before_account_and_group_model_policies() {
    use gateway_core::{
        account::{AccountModelAccess, AccountModelAccessMode, ProviderAccountId},
        operation::{
            GenerateRequest, Operation, ProtocolPayload, RawJsonPayload, TokenCountRequest,
        },
        routing::{
            AccountModelMetadata, AgentModelListing, ClientRoutingScope, FrozenAccountScope,
            ProviderModel, ReasoningModelVariant, RoutingContext, RoutingGroupSnapshot,
            RuntimeAccount, RuntimeAccountDirectory, RuntimeSnapshot,
        },
        validation::RoutingError,
    };
    use std::collections::BTreeSet;
    let provider = ProviderKind::new("alpha").unwrap();
    let declared = ProviderAccountId::new("acct_declared").unwrap();
    let other = ProviderAccountId::new("acct_other").unwrap();
    let high_only = ProviderAccountId::new("acct_high").unwrap();
    let group = gateway_core::routing::AccountGroupId::new(format!("grp_{:032x}", 1)).unwrap();
    let scope = Arc::new(FrozenAccountScope::new(
        Arc::new(
            RuntimeAccountDirectory::new(BTreeMap::from_iter(
                [declared.clone(), other.clone(), high_only.clone()]
                    .into_iter()
                    .map(|id| {
                        (
                            id,
                            RuntimeAccount::new(provider.clone(), BTreeSet::from([group.clone()])),
                        )
                    }),
            ))
            .with_group_model_access(BTreeMap::from([(
                group.clone(),
                AccountModelAccess::new(
                    AccountModelAccessMode::Allowlist,
                    vec!["family-medium".into()],
                )
                .unwrap(),
            )])),
        ),
        ClientRoutingScope::restricted(
            vec![RoutingGroupSnapshot::new(group.clone(), "Group".into())],
            BTreeSet::from([group]),
            BTreeSet::from([provider.clone()]),
        )
        .unwrap(),
    ));
    let genai = |caps: ModelCapabilities| {
        caps.with_generation_protocol("genai")
            .with_translated_generation_protocols(["openai"])
            .with_upstream_feature_validation()
    };
    let caps = || {
        genai(ModelCapabilities::new(
            BTreeSet::from([OperationKind::Generate, OperationKind::CountTokens]),
            None,
        ))
    };
    let variants = BTreeMap::from_iter(["medium", "high"].map(|level| {
        (
            level.into(),
            ReasoningModelVariant {
                model: UpstreamModelId::new(format!("family-{level}")).unwrap(),
                accounts: if level == "medium" {
                    BTreeSet::from([declared.clone()])
                } else {
                    BTreeSet::from([declared.clone(), high_only.clone()])
                },
            },
        )
    }));
    let snapshot = RuntimeSnapshot::new(
        revision(1),
        SettingsValues::new(
            2,
            "smart",
            BTreeMap::from([
                ("alias".into(), "family".into()),
                ("pinned".into(), "family-medium".into()),
            ]),
            None,
            None,
        ),
        vec![provider.clone()],
        vec![
            ProviderModel::new(
                provider.clone(),
                UpstreamModelId::new("family").unwrap(),
                caps()
                    .with_reasoning_variants(variants)
                    .with_dedicated_web_search(BTreeMap::from([(
                        declared.clone(),
                        UpstreamModelId::new("search").unwrap(),
                    )])),
            )
            .with_presentation(
                ModelPresentation::default()
                    .with_reasoning(Some("high".into()), vec!["medium".into(), "high".into()]),
            ),
            ProviderModel::new(
                provider.clone(),
                UpstreamModelId::new("family-medium").unwrap(),
                caps()
                    .with_dedicated_web_search(BTreeMap::from([(
                        declared.clone(),
                        UpstreamModelId::new("search").unwrap(),
                    )]))
                    .with_account_metadata(BTreeMap::from([
                        (
                            declared.clone(),
                            AccountModelMetadata {
                                max_output_tokens: Some(25),
                                agent_listing: AgentModelListing::Listed {
                                    order: 0,
                                    display_name: "Family Medium".into(),
                                },
                            },
                        ),
                        (
                            other.clone(),
                            AccountModelMetadata {
                                agent_listing: AgentModelListing::Hidden,
                                ..Default::default()
                            },
                        ),
                    ])),
            ),
            ProviderModel::new(
                provider.clone(),
                UpstreamModelId::new("family-high").unwrap(),
                genai(ModelCapabilities::from_operation_accounts(
                    BTreeMap::from([
                        (
                            OperationKind::Generate,
                            [declared.clone(), high_only.clone()].into(),
                        ),
                        (OperationKind::CountTokens, [declared.clone()].into()),
                    ]),
                    None,
                ))
                .with_account_metadata(BTreeMap::from([
                    (declared.clone(), AccountModelMetadata::default()),
                    (
                        high_only.clone(),
                        AccountModelMetadata {
                            max_output_tokens: Some(100),
                            ..Default::default()
                        },
                    ),
                ])),
            ),
            ProviderModel::new(
                provider.clone(),
                UpstreamModelId::new("pinned").unwrap(),
                caps(),
            )
            .with_presentation(ModelPresentation::default()),
        ],
        vec![],
    )
    .unwrap();
    let search_body = serde_json::json!({"input":"query","tools":[{"type":"web_search"}],"tool_choice":"required"});
    let search = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", search_body.as_object().unwrap().clone()).unwrap(),
    ));
    assert!(matches!(
        snapshot.plan(
            &PublicModelId::new("family-medium").unwrap(),
            &search,
            scope.clone(),
            &RoutingContext::default()
        ),
        Err(RoutingError::GroupModelDenied)
    ));
    let native_search = Operation::Generate(
        GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                "genai",
                serde_json::json!({"tools":[{"googleSearch":{}}]})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap()
            .with_context(
                serde_json::json!({"stream":false})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .requiring_native_protocol(),
    );
    assert!(matches!(
        snapshot.plan(
            &PublicModelId::new("alias").unwrap(),
            &native_search,
            scope.clone(),
            &RoutingContext::default()
        ),
        Err(RoutingError::GroupModelDenied)
    ));
    let old_account =
        Arc::new(scope.restricted_to(&BTreeSet::new(), &BTreeSet::from([other.clone()])));
    assert!(matches!(
        snapshot.plan(
            &PublicModelId::new("family-medium").unwrap(),
            &search,
            old_account,
            &RoutingContext::default()
        ),
        Err(RoutingError::WebSearchUnavailable)
    ));
    let operation = |level: &str, count: bool| {
        let body = serde_json::json!({"contents":[], "generationConfig":{"thinkingConfig":{"thinkingLevel":level}}});
        if count {
            let body = serde_json::json!({"generateContentRequest": body});
            Operation::CountTokens(
                TokenCountRequest::from_raw_json(
                    RawJsonPayload::new(
                        "genai",
                        bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
                    )
                    .unwrap(),
                )
                .requiring_native_protocol(),
            )
        } else {
            Operation::Generate(
                GenerateRequest::from_protocol_payload(
                    ProtocolPayload::json_object("genai", body.as_object().unwrap().clone())
                        .unwrap(),
                )
                .requiring_native_protocol(),
            )
        }
    };
    let base = PublicModelId::new("family").unwrap();
    let profiles = snapshot.public_model_profiles_for_scope(&scope);
    assert_eq!(
        profiles
            .iter()
            .map(|profile| profile.model().as_str())
            .collect::<Vec<_>>(),
        ["alias", "family"]
    );
    for profile in &profiles {
        assert_eq!(
            profile.presentation().supported_reasoning_efforts(),
            ["medium"]
        );
        assert_eq!(
            profile.presentation().default_reasoning_effort(),
            Some("medium")
        );
    }
    let all = FrozenAccountScope::new(
        Arc::clone(scope.directory()),
        ClientRoutingScope::all_accounts(),
    );
    let routed = snapshot
        .plan(
            &base,
            &native_search,
            Arc::new(all.clone()),
            &RoutingContext::default(),
        )
        .unwrap();
    let [target] = routed.candidates() else {
        panic!("one search target across multiple allowed members")
    };
    assert_eq!(target.upstream_model().unwrap().as_str(), "search");
    assert!(target.account_scope().allows(&declared));
    assert!(!target.account_scope().allows(&other));
    assert!(!target.account_scope().allows(&high_only));
    let only_high_scope =
        Arc::new(all.restricted_to(&BTreeSet::new(), &BTreeSet::from([high_only])));
    let high_model = UpstreamModelId::new("family-high").unwrap();
    for (count, supported) in [(false, true), (true, false)] {
        let request = operation("", count);
        let listed = snapshot.public_models_for_operation(&only_high_scope, &request);
        for name in ["family", "family-high", "alias"] {
            assert_eq!(
                listed.contains(&PublicModelId::new(name).unwrap()),
                supported,
                "{name} {count}"
            );
        }
        assert_eq!(
            snapshot
                .plan_provider_endpoint(
                    &provider,
                    Some(&high_model),
                    &request,
                    only_high_scope.clone(),
                    &Default::default()
                )
                .is_ok(),
            supported
        );
    }
    assert!(matches!(
        snapshot.plan(
            &base,
            &native_search,
            only_high_scope.clone(),
            &RoutingContext::default()
        ),
        Err(RoutingError::WebSearchUnavailable)
    ));
    let only_high = snapshot.public_model_profiles_for_scope(&only_high_scope);
    assert_eq!(only_high.len(), 2);
    for profile in only_high {
        assert_eq!(
            profile.presentation().supported_reasoning_efforts(),
            ["high"]
        );
    }
    // 显式输出只约束返回已知上限的账号，旧目录仍能由上游校验
    let output_request = |tokens| {
        let body = serde_json::json!({"contents":[],"generationConfig":{"maxOutputTokens":tokens,"thinkingConfig":{"thinkingLevel":"MEDIUM"}}});
        Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("genai", body.as_object().unwrap().clone()).unwrap(),
        ))
    };
    assert!(
        snapshot
            .plan(
                &base,
                &output_request(25),
                scope.clone(),
                &RoutingContext::default()
            )
            .is_ok()
    );
    assert!(
        snapshot
            .plan(
                &base,
                &output_request(26),
                scope.clone(),
                &RoutingContext::default()
            )
            .is_err()
    );
    let direct = snapshot
        .plan(
            &PublicModelId::new("family-medium").unwrap(),
            &output_request(26),
            scope.clone(),
            &RoutingContext::default(),
        )
        .unwrap();
    assert!(!direct.candidates()[0].account_scope().allows(&declared));
    assert!(direct.candidates()[0].account_scope().allows(&other));
    for count in [false, true] {
        for name in ["family", "alias"] {
            for level in ["MEDIUM", "medium"] {
                let request = operation(level, count);
                let plan = snapshot
                    .plan(
                        &PublicModelId::new(name).unwrap(),
                        &request,
                        scope.clone(),
                        &RoutingContext::default(),
                    )
                    .unwrap();
                let candidate = &plan.candidates()[0];
                assert_eq!(
                    candidate.upstream_model().unwrap().as_str(),
                    "family-medium"
                );
                assert!(candidate.account_scope().allows(&declared));
                assert!(!candidate.account_scope().allows(&other));
            }
        }
        assert!(matches!(
            snapshot.plan(
                &base,
                &operation("HIGH", count),
                scope.clone(),
                &RoutingContext::default()
            ),
            Err(RoutingError::GroupModelDenied)
        ));
        for level in ["", "unsupported"] {
            assert!(matches!(
                snapshot.plan(
                    &base,
                    &operation(level, count),
                    scope.clone(),
                    &RoutingContext::default()
                ),
                Err(RoutingError::InvalidReasoningVariant)
            ));
        }
        let listed = snapshot.public_models_for_operation(&scope, &operation("", count));
        assert!(listed.contains(&base));
        let other_only =
            Arc::new(scope.restricted_to(&BTreeSet::new(), &BTreeSet::from([other.clone()])));
        let metadata = snapshot.model_metadata_for_operation(&other_only, &operation("", count));
        for name in ["family-medium", "pinned"] {
            let entry = metadata
                .iter()
                .find(|entry| entry.model.as_str() == name)
                .unwrap();
            assert_eq!(entry.sources.len(), 1);
            assert_eq!(entry.sources[0].target.as_str(), "family-medium");
            assert_eq!(
                entry.sources[0].metadata.unwrap().agent_listing,
                AgentModelListing::Hidden
            );
        }
        assert!(
            !snapshot
                .public_models_for_operation(&other_only, &operation("", count))
                .contains(&base)
        );
        assert!(
            snapshot
                .plan(
                    &base,
                    &operation("MEDIUM", count),
                    other_only,
                    &RoutingContext::default()
                )
                .is_err()
        );
    }
    // 完整型号不受正文中的其他档位重定向
    let direct = PublicModelId::new("family-medium").unwrap();
    assert_eq!(
        snapshot
            .plan(
                &direct,
                &operation("HIGH", false),
                scope.clone(),
                &RoutingContext::default()
            )
            .unwrap()
            .candidates()[0]
            .upstream_model()
            .unwrap()
            .as_str(),
        "family-medium"
    );
    let incompatible = Operation::Generate(
        GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("other-wire", Default::default()).unwrap(),
        )
        .requiring_native_protocol(),
    );
    assert!(
        !snapshot
            .public_models_for_operation(&scope, &incompatible)
            .contains(&base)
    );
    let blocked = Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([
            (
                declared.clone(),
                RuntimeAccount::new(provider.clone(), BTreeSet::new()).with_model_access(
                    AccountModelAccess::new(
                        AccountModelAccessMode::Allowlist,
                        vec!["unrelated".into()],
                    )
                    .unwrap(),
                ),
            ),
            (
                other.clone(),
                RuntimeAccount::new(provider.clone(), BTreeSet::new()),
            ),
        ]))),
        ClientRoutingScope::all_accounts(),
    ));
    assert!(
        !snapshot
            .public_models_for_operation(&blocked, &operation("", false))
            .contains(&base)
    );
    assert!(
        snapshot
            .public_model_profiles_for_scope(&blocked)
            .is_empty()
    );
    assert!(
        snapshot
            .plan(
                &base,
                &operation("MEDIUM", false),
                blocked,
                &RoutingContext::default()
            )
            .is_err()
    );
    // 同名插件模型也不能把分组候选重新扩大到未声明成员关系的账号
    let snapshot = snapshot.with_extensions(Some(ExtensionSetReference::new(
        ExtensionSetId::new("group-collision".into()).unwrap(),
        Arc::new(ModelLease(vec![gateway_core::routing::ContributedModel {
            owner: "fixture".into(),
            protocol: "genai".into(),
            id: base.clone(),
            provider,
            accounts: Arc::new(BTreeSet::from([other.clone()])),
            capabilities: caps(),
            presentation: ModelPresentation::new(None, None),
        }])),
    )));
    let plan = snapshot
        .plan(
            &base,
            &operation("MEDIUM", false),
            scope,
            &RoutingContext::default(),
        )
        .unwrap();
    assert!(plan.candidates()[0].account_scope().allows(&declared));
    assert!(!plan.candidates()[0].account_scope().allows(&other));
}

#[derive(Clone)]
struct TestSnapshotStore {
    facts: Arc<Mutex<Result<SnapshotFacts, SnapshotStoreError>>>,
    current_revision: Arc<Mutex<Result<ConfigRevision, SnapshotStoreError>>>,
}

impl TestSnapshotStore {
    fn new(facts: Result<SnapshotFacts, SnapshotStoreError>) -> Self {
        let current_revision = facts.as_ref().map(facts_revision).map_err(Clone::clone);
        Self {
            facts: Arc::new(Mutex::new(facts)),
            current_revision: Arc::new(Mutex::new(current_revision)),
        }
    }
}

impl SnapshotStorePort for TestSnapshotStore {
    fn load_snapshot_facts(&self) -> BoxFuture<'_, Result<SnapshotFacts, SnapshotStoreError>> {
        Box::pin(async move { self.facts.lock().expect("facts lock").clone() })
    }

    fn current_config_revision(&self) -> BoxFuture<'_, Result<ConfigRevision, SnapshotStoreError>> {
        Box::pin(async move { self.current_revision.lock().expect("revision lock").clone() })
    }
}

struct SequencedSnapshotStore {
    facts: Vec<SnapshotFacts>,
    loads: AtomicUsize,
    current_revision: ConfigRevision,
}

impl SnapshotStorePort for SequencedSnapshotStore {
    fn load_snapshot_facts(&self) -> BoxFuture<'_, Result<SnapshotFacts, SnapshotStoreError>> {
        Box::pin(async move {
            let index = self.loads.fetch_add(1, Ordering::SeqCst);
            Ok(self.facts[index.min(self.facts.len() - 1)].clone())
        })
    }

    fn current_config_revision(&self) -> BoxFuture<'_, Result<ConfigRevision, SnapshotStoreError>> {
        Box::pin(async move { Ok(self.current_revision) })
    }
}

#[derive(Default)]
struct PublishingCatalog {
    generation: AtomicU64,
    queries: AtomicUsize,
    bindings: Mutex<Vec<Option<ExtensionSetId>>>,
}

struct TestExtensionLease {
    drops: Arc<AtomicUsize>,
}

impl Drop for TestExtensionLease {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

impl ExtensionSetLease for TestExtensionLease {
    fn is_ready(&self) -> bool {
        true
    }
}

struct CountingExtensionPreparation {
    prepares: AtomicUsize,
    drops: Arc<AtomicUsize>,
}

struct AliasLease(Vec<ContributedModelAlias>);

struct ModelLease(Vec<gateway_core::routing::ContributedModel>);

#[test]
fn same_name_native_and_adapted_sources_keep_account_capabilities_separate() {
    use gateway_core::{
        account::{AccountModelAccess, AccountModelAccessMode, ProviderAccountId},
        operation::{Feature, GenerateRequest, Operation, ProtocolPayload},
        routing::{ContributedModel, SupportLevel},
    };
    struct Catalog(ModelCapabilities);
    impl ProviderCatalogPort for Catalog {
        fn catalog_generations(&self) -> BTreeMap<ProviderKind, ProviderCatalogGeneration> {
            [(
                ProviderKind::new("alpha").unwrap(),
                ProviderCatalogGeneration::new(1),
            )]
            .into()
        }
        fn query_model_capabilities(
            &self,
            _: &ProviderKind,
        ) -> BoxFuture<'_, Result<Vec<ProviderModelCapabilities>, ProviderCatalogUnavailable>>
        {
            Box::pin(async {
                Ok(vec![
                    ProviderModelCapabilities::new(
                        UpstreamModelId::new("shared-model").unwrap(),
                        self.0
                            .clone()
                            .with_feature(Feature::Tools, SupportLevel::Native),
                    )
                    .with_catalog_accounts([ProviderAccountId::new("acct_a").unwrap()].into())
                    .with_presentation(ModelPresentation::new(Some("Native".into()), None)),
                ])
            })
        }
    }
    let id = PublicModelId::new("shared-model").unwrap();
    let b = ProviderAccountId::new("acct_b").unwrap();
    let mut contribution = ContributedModel {
        owner: "fixture".into(),
        protocol: "openai".into(),
        id: id.clone(),
        provider: ProviderKind::new("alpha").unwrap(),
        accounts: Arc::new([b.clone()].into()),
        capabilities: super::capabilities(),
        presentation: ModelPresentation::new(Some("Adapted".into()), None),
    };
    let facts = SnapshotFacts::new(
        revision(1),
        revision(1),
        super::settings(),
        vec![],
        vec![],
        ["acct_a", "acct_b", "acct_c"]
            .into_iter()
            .map(|id| {
                SnapshotProviderAccountFacts::new(ProviderAccountId::new(id).unwrap(), "alpha")
                    .with_model_access(
                        AccountModelAccess::new(
                            AccountModelAccessMode::Allowlist,
                            vec![
                                if id == "acct_c" {
                                    "other"
                                } else {
                                    "shared-model"
                                }
                                .into(),
                            ],
                        )
                        .unwrap(),
                    )
            })
            .collect(),
        vec![],
    );
    let load_native = |capabilities| {
        block_on(
            RuntimeSnapshotCompiler::new(
                Arc::new(TestSnapshotStore::new(Ok(facts.clone()))),
                Arc::new(Catalog(capabilities)),
            )
            .compile(),
        )
        .unwrap()
    };
    let native = load_native(super::capabilities());
    let scope = native.all_account_scope();
    let b_only = Arc::new(scope.restricted_to(&Default::default(), &[b.clone()].into()));
    assert!(native.public_models_for_scope(&b_only).is_empty());
    assert!(native.allows_public_model_for_account(&id, &b_only, &b));
    let c = ProviderAccountId::new("acct_c").unwrap();
    assert!(!native.allows_public_model_for_account(&id, &scope, &c));
    assert!(!native.allows_public_model_for_account(&id, &b_only, &c));
    assert!(
        native
            .plan(
                &id,
                &super::operation(),
                b_only.clone(),
                &Default::default()
            )
            .unwrap()
            .candidates()[0]
            .account_scope()
            .allows(&b)
    );
    let native = load_native(ModelCapabilities::from_operation_accounts(
        [(
            OperationKind::Generate,
            [ProviderAccountId::new("acct_a").unwrap()].into(),
        )]
        .into(),
        None,
    ));
    assert!(
        native
            .plan(
                &id,
                &super::operation(),
                b_only.clone(),
                &Default::default()
            )
            .is_err()
    );
    let snapshot = native.with_extensions(Some(ExtensionSetReference::new(
        ExtensionSetId::new("adapted".into()).unwrap(),
        Arc::new(ModelLease(vec![contribution.clone()])),
    )));
    assert_eq!(snapshot.public_models_for_scope(&b_only), vec![id.clone()]);
    assert_eq!(
        snapshot.public_model_profiles_for_scope(&b_only)[0].presentation(),
        &contribution.presentation
    );
    let plan = snapshot
        .plan(
            &id,
            &super::operation(),
            b_only.clone(),
            &Default::default(),
        )
        .unwrap();
    assert!(plan.candidates()[0].account_scope().allows(&b));
    let tools = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            serde_json::json!({"model":"shared-model","tools":[{"type":"function","name":"test"}]})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap(),
    ));
    assert!(
        snapshot
            .plan(&id, &tools, b_only, &Default::default())
            .is_err()
    );
    let plan = snapshot
        .plan(&id, &tools, scope.clone(), &Default::default())
        .unwrap();
    assert!(
        plan.candidates()[0]
            .account_scope()
            .allows(&ProviderAccountId::new("acct_a").unwrap())
    );
    assert!(!plan.candidates()[0].account_scope().allows(&b));
    contribution.accounts = Arc::new([ProviderAccountId::new("acct_c").unwrap()].into());
    let denied = snapshot.with_extensions(Some(ExtensionSetReference::new(
        ExtensionSetId::new("denied".into()).unwrap(),
        Arc::new(ModelLease(vec![contribution])),
    )));
    let c_only = Arc::new(scope.restricted_to(
        &Default::default(),
        &[ProviderAccountId::new("acct_c").unwrap()].into(),
    ));
    assert!(denied.public_models_for_scope(&c_only).is_empty());
    assert!(
        denied
            .plan(&id, &super::operation(), c_only, &Default::default())
            .is_err()
    );
}

impl ExtensionSetLease for ModelLease {
    fn is_ready(&self) -> bool {
        true
    }
    fn models(&self) -> &[gateway_core::routing::ContributedModel] {
        &self.0
    }
}

#[test]
fn native_model_without_presentation_cannot_borrow_an_unauthorized_plugin_profile() {
    let snapshot = super::snapshot().with_extensions(Some(ExtensionSetReference::new(
        ExtensionSetId::new("private-profile".into()).unwrap(),
        Arc::new(ModelLease(vec![gateway_core::routing::ContributedModel {
            owner: "fixture".into(),
            protocol: "openai".into(),
            id: PublicModelId::new("gpt-5.5").unwrap(),
            provider: ProviderKind::new("openai").unwrap(),
            accounts: Arc::new(
                [gateway_core::account::ProviderAccountId::new("acct_private").unwrap()].into(),
            ),
            capabilities: super::capabilities(),
            presentation: ModelPresentation::new(Some("Private model".into()), None),
        }])),
    )));
    assert!(
        snapshot
            .public_model_profiles_for_scope(&super::account_scope())
            .is_empty()
    );
}

#[test]
fn adapted_models_limit_visibility_and_routing_to_capable_authorized_accounts() {
    use gateway_core::{
        account::ProviderAccountId,
        operation::{Feature, GenerateRequest, Operation, ProtocolPayload},
        routing::{
            ClientRoutingScope, ContributedModel, FrozenAccountScope, RuntimeAccount,
            RuntimeAccountDirectory, SupportLevel,
        },
    };
    let account = ProviderAccountId::new("acct_openai").unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    let id = PublicModelId::new("adapted-model").unwrap();
    let contribution = ContributedModel {
        owner: "fixture".into(),
        protocol: "openai".into(),
        id: id.clone(),
        provider,
        accounts: Arc::new([account.clone()].into()),
        capabilities: super::capabilities(),
        presentation: ModelPresentation::new(Some("Adapted".into()), None),
    };
    let snapshot = super::snapshot().with_extensions(Some(ExtensionSetReference::new(
        ExtensionSetId::new("models".into()).unwrap(),
        Arc::new(ModelLease(vec![contribution.clone()])),
    )));
    let scope = super::account_scope();
    assert!(snapshot.public_models_for_scope(&scope).contains(&id));
    assert!(snapshot.allows_public_model_for_account(&id, &scope, &account));
    let undeclared = ProviderAccountId::new("acct_undeclared").unwrap();
    let all = FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([(
            undeclared.clone(),
            RuntimeAccount::new(ProviderKind::new("openai").unwrap(), Default::default()),
        )]))),
        ClientRoutingScope::all_accounts(),
    );
    assert!(!snapshot.allows_public_model_for_account(&id, &all, &undeclared));
    assert!(
        snapshot
            .public_model_profiles_for_scope(&scope)
            .iter()
            .any(|p| p.model() == &id)
    );
    let plan = snapshot
        .plan(&id, &super::operation(), scope.clone(), &Default::default())
        .unwrap();
    assert_eq!(plan.candidates().len(), 1);
    assert!(plan.candidates()[0].account_scope().allows(&account));
    let other = Arc::new(scope.restricted_to(
        &Default::default(),
        &[ProviderAccountId::new("acct_xai").unwrap()].into(),
    ));
    assert!(!snapshot.public_models_for_scope(&other).contains(&id));
    assert!(
        snapshot
            .plan(&id, &super::operation(), other, &Default::default())
            .is_err()
    );
    let tools = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", serde_json::json!({"model":"adapted-model","input":[],"tools":[{"type":"function","name":"test","parameters":{}}]}).as_object().unwrap().clone()).unwrap(),
    ));
    assert!(
        snapshot
            .plan(&id, &tools, scope.clone(), &Default::default())
            .is_err()
    );
    let mut supported = contribution;
    supported.capabilities = supported
        .capabilities
        .with_feature(Feature::Tools, SupportLevel::Native);
    let capable = snapshot.with_extensions(Some(ExtensionSetReference::new(
        ExtensionSetId::new("capable".into()).unwrap(),
        Arc::new(ModelLease(vec![supported])),
    )));
    assert!(
        capable
            .plan(&id, &tools, scope, &Default::default())
            .is_ok()
    );
}

impl ExtensionSetLease for AliasLease {
    fn is_ready(&self) -> bool {
        true
    }
    fn model_aliases(&self) -> &[ContributedModelAlias] {
        &self.0
    }
}

struct AliasPreparation(ExtensionSetReference);

impl ExtensionPreparationPort for AliasPreparation {
    fn prepare(
        &self,
        _: ConfigRevision,
    ) -> BoxFuture<'_, Result<ExtensionSetReference, ExtensionPreparationError>> {
        Box::pin(async move { Ok(self.0.clone()) })
    }
}

struct PlatformLease {
    platforms: Vec<ContributedProvider>,
    models: Vec<ContributedModel>,
}

impl ExtensionSetLease for PlatformLease {
    fn is_ready(&self) -> bool {
        true
    }

    fn providers(&self) -> &[ContributedProvider] {
        &self.platforms
    }

    fn models(&self) -> &[ContributedModel] {
        &self.models
    }
}

pub(super) fn platform_snapshot() -> gateway_core::routing::RuntimeSnapshot {
    use gateway_core::{
        account::{AccountModelAccess, AccountModelAccessMode, ProviderAccountId},
        routing::AccountGroupId,
    };
    let group = |n| AccountGroupId::new(format!("grp_{n:032x}")).unwrap();
    let policy = |key, groups| {
        SnapshotClientPolicyFacts::new(
            ClientApiKeyId::new(key).unwrap(),
            PlaintextClientApiKey::new(format!("sk_{key}")).unwrap(),
            groups,
            RateLimits::unlimited(),
        )
    };
    let only = |name: &str| {
        AccountModelAccess::new(AccountModelAccessMode::Allowlist, vec![name.to_owned()]).unwrap()
    };
    let native = ProviderAccountId::new("acct_native").unwrap();
    let mut accounts = vec![
        SnapshotProviderAccountFacts::new(native.clone(), "alpha")
            .with_authentication_kind("oauth".into()),
    ];
    let mut members = vec![SnapshotAccountGroupMemberFacts::new(group(1), native)];
    let mut lease = PlatformLease {
        platforms: vec![],
        models: vec![],
    };
    for (n, name) in [(1, "a"), (2, "b")] {
        let provider = ProviderKind::new(format!("p-team-{name}")).unwrap();
        let id = PublicModelId::new(format!("{provider}/chat")).unwrap();
        let account = ProviderAccountId::new(format!("acct_{name}")).unwrap();
        accounts.push(
            SnapshotProviderAccountFacts::new(account.clone(), provider.as_str())
                .with_model_access(only("chat-v2")),
        );
        members.push(SnapshotAccountGroupMemberFacts::new(
            group(n),
            account.clone(),
        ));
        lease.platforms.push(ContributedProvider {
            owner: name.into(),
            plugin_id: "team".into(),
            provider: provider.clone(),
            models: [(id.clone(), UpstreamModelId::new("chat-v2").unwrap())].into(),
        });
        lease.models.push(ContributedModel {
            owner: name.into(),
            provider,
            id,
            accounts: Arc::new([account].into()),
            capabilities: super::capabilities(),
            protocol: "openai".into(),
            presentation: ModelPresentation::new(Some(name.into()), None),
        });
    }
    for n in [3, 4] {
        members.push(SnapshotAccountGroupMemberFacts::new(
            group(n),
            ProviderAccountId::new("acct_a").unwrap(),
        ));
    }
    let facts = SnapshotFacts::new(
        revision(1),
        revision(1),
        SettingsValues::new(
            3,
            "smart",
            [
                ("short".into(), "p-team-a/chat".into()),
                ("chain".into(), "short".into()),
                ("unavailable".into(), "p-missing/chat".into()),
            ]
            .into(),
            None,
            None,
        ),
        vec![
            policy("key_all", vec![]),
            policy("key_first", vec![group(1)]),
            policy("key_both", vec![group(1), group(2)]),
            policy("key_split", vec![group(2), group(3)]),
            policy("key_disabled", vec![group(4)]),
        ],
        vec![
            SnapshotAccountGroupFacts::new(group(1), "First".into(), true),
            SnapshotAccountGroupFacts::new(group(2), "Second".into(), true)
                .with_model_access(only("chat-v2")),
            SnapshotAccountGroupFacts::new(group(3), "Public name".into(), true)
                .with_model_access(only("p-team-a/chat")),
            SnapshotAccountGroupFacts::new(group(4), "Disabled".into(), false),
        ],
        accounts,
        members,
    );
    block_on(
        RuntimeSnapshotCompiler::new(
            Arc::new(TestSnapshotStore::new(Ok(facts))),
            Arc::new(TestCatalog::Discovery),
        )
        .with_extensions(Arc::new(AliasPreparation(ExtensionSetReference::new(
            ExtensionSetId::new("platforms".into()).unwrap(),
            Arc::new(lease),
        ))))
        .compile(),
    )
    .unwrap()
}

#[test]
fn qualified_models_and_aliases_keep_provider_and_authorized_account_through_planning() {
    use gateway_core::{
        account::ProviderAccountId,
        routing::{DirectAccountModel, RoutingContext},
    };
    let snapshot = platform_snapshot();
    let scope = snapshot
        .client_policy(&ClientApiKeyId::new("key_both").unwrap())
        .unwrap()
        .account_scope();
    let native = ProviderKind::new("alpha").unwrap();
    let direct = UpstreamModelId::new("listed-model").unwrap();
    let operation = super::operation();
    let catalog = snapshot.public_models_for_operation(scope, &operation);
    let profiles = snapshot.public_model_profiles_for_scope(scope);
    for (public, name) in [
        ("p-team-a/chat", "a"),
        ("short", "a"),
        ("chain", "a"),
        ("p-team-b/chat", "b"),
    ] {
        let model = PublicModelId::new(public).unwrap();
        let provider = ProviderKind::new(format!("p-team-{name}")).unwrap();
        let account = ProviderAccountId::new(format!("acct_{name}")).unwrap();
        assert!(catalog.contains(&model));
        assert!(profiles.iter().any(|profile| profile.model() == &model));
        assert!(snapshot.allows_public_model_for_account(&model, scope, &account));
        assert!(!snapshot.contains_public_model_for_provider(&model, &native));
        let plan = snapshot
            .plan_with_direct_account_model(
                &model,
                &operation,
                scope.clone(),
                &Default::default(),
                DirectAccountModel {
                    provider: &native,
                    model: &direct,
                    continuation_owner: None,
                },
                |_| panic!("plugin models do not use native substitution"),
            )
            .unwrap();
        let [candidate] = plan.candidates() else {
            panic!("expected one provider")
        };
        assert_eq!(candidate.provider(), &provider);
        assert_eq!(candidate.upstream_model().unwrap().as_str(), "chat-v2");
        assert!(
            candidate
                .account_scope()
                .allowed_account_ids()
                .eq([&account])
        );
        let blocked = RoutingContext {
            blocked_providers: [provider].into(),
            ..Default::default()
        };
        assert!(
            snapshot
                .plan(&model, &operation, scope.clone(), &blocked)
                .is_err()
        );
        assert!(
            snapshot
                .plan(
                    &model,
                    &super::image_operation(),
                    scope.clone(),
                    &Default::default()
                )
                .is_err()
        );
    }
    // 没有配置映射的短名仍由内置发现型平台处理
    let raw = PublicModelId::new("chat-v2").unwrap();
    let plan = snapshot
        .plan(&raw, &operation, scope.clone(), &Default::default())
        .unwrap();
    assert_eq!(plan.candidates().len(), 1);
    assert_eq!(plan.candidates()[0].provider(), &native);
}

#[test]
fn request_aliases_can_select_platforms_without_capturing_existing_names_or_expanding_access() {
    use gateway_core::routing::request_settings::RequestSettings;
    let snapshot = platform_snapshot();
    let scope = snapshot
        .client_policy(&ClientApiKeyId::new("key_both").unwrap())
        .unwrap()
        .account_scope();
    let configured = |entries: &[(&str, &str)]| {
        snapshot.settings().clone().with_model_mappings(
            entries
                .iter()
                .map(|&(name, target)| (name.to_owned(), target.to_owned()))
                .collect(),
        )
    };
    for (name, target) in [
        ("listed-model", "p-team-a/chat"),
        ("p-team-a/chat", "listed-model"),
        ("p-team-a/chat", "p-team-b/chat"),
    ] {
        let view = snapshot
            .with_settings(&configured(&[(name, target)]))
            .unwrap();
        let model = PublicModelId::new(name).unwrap();
        assert!(!view.public_models_for_scope(scope).contains(&model));
        assert!(
            view.plan(
                &model,
                &super::operation(),
                scope.clone(),
                &Default::default()
            )
            .is_err()
        );
    }
    let base = [("short", "p-team-a/chat"), ("chain", "short")];
    let request = RequestSettings::new(Arc::new(
        snapshot.with_settings(&configured(&base)).unwrap(),
    ));
    let changed = request
        .replace(
            configured(&[
                ("short", "p-team-b/chat"),
                base[1],
                ("native", "listed-model"),
            ]),
            "rewriter",
        )
        .unwrap();
    assert_eq!(changed.snapshot().mapped_model("native"), "listed-model");
    let chain = PublicModelId::new("chain").unwrap();
    for (view, expected) in [
        (request.snapshot(), "p-team-a"),
        (changed.snapshot(), "p-team-b"),
    ] {
        let plan = view
            .plan(
                &chain,
                &super::operation(),
                scope.clone(),
                &Default::default(),
            )
            .unwrap();
        assert_eq!(plan.candidates()[0].provider().as_str(), expected);
        let first = view
            .client_policy(&ClientApiKeyId::new("key_first").unwrap())
            .unwrap()
            .account_scope();
        assert_eq!(
            view.contains_public_model_for_scope(&chain, first),
            expected == "p-team-a"
        );
        assert_eq!(
            view.plan(
                &chain,
                &super::operation(),
                first.clone(),
                &Default::default()
            )
            .is_ok(),
            expected == "p-team-a"
        );
    }
}

#[test]
fn platform_protocol_and_operation_declarations_govern_catalog_and_execution_together() {
    use gateway_core::operation::{
        GenerateRequest, ImageRequest, ImageRequestKind, Operation, ProtocolPayload,
        RawJsonPayload, StandaloneSearchRequest, TokenCountRequest,
    };
    let protocol = "example-v2";
    let raw = RawJsonPayload::new(protocol, bytes::Bytes::from_static(b"{}")).unwrap();
    let operations = [
        Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object(protocol, Default::default()).unwrap(),
            )
            .requiring_native_protocol(),
        ),
        Operation::GenerateImage(ImageRequest::from_raw_json(
            ImageRequestKind::Generation,
            raw.clone(),
        )),
        Operation::Search(StandaloneSearchRequest::from_raw_json(raw.clone())),
        Operation::CountTokens(TokenCountRequest::from_raw_json(raw).requiring_native_protocol()),
    ];
    let base = platform_snapshot();
    let set = base.extensions().unwrap();
    let scope = base
        .client_policy(&ClientApiKeyId::new("key_both").unwrap())
        .unwrap()
        .account_scope();
    let model = PublicModelId::new("p-team-a/chat").unwrap();
    let alias = PublicModelId::new("short").unwrap();
    let other = PublicModelId::new("p-team-b/chat").unwrap();
    let declarations = operations
        .iter()
        .map(std::slice::from_ref)
        .chain([operations.as_slice()]);
    for (index, declared) in declarations.enumerate() {
        let mut source = set.models()[0].clone();
        source.protocol = protocol.into();
        source.capabilities =
            ModelCapabilities::new(declared.iter().map(Operation::kind).collect(), None);
        let view = base
            .clone()
            .with_extensions(Some(ExtensionSetReference::new(
                ExtensionSetId::new(format!("operations-{index}")).unwrap(),
                Arc::new(PlatformLease {
                    platforms: set.providers().to_vec(),
                    models: vec![source, set.models()[1].clone()],
                }),
            )));
        for operation in &operations {
            let allowed = declared.contains(operation);
            let catalog = view.public_models_for_operation(scope, operation);
            assert!(!catalog.contains(&other));
            let metadata = view.model_metadata_for_operation(scope, operation);
            for id in [&model, &alias] {
                assert_eq!(catalog.contains(id), allowed);
                let entry = metadata.iter().find(|entry| &entry.model == id);
                assert_eq!(
                    entry.map(|entry| entry.sources[0].target.as_str()),
                    allowed.then_some("chat-v2")
                );
                assert_eq!(
                    view.plan(id, operation, scope.clone(), &Default::default())
                        .is_ok(),
                    allowed
                );
            }
        }
        let openai = view.public_models_for_operation(scope, &super::operation());
        assert!(!openai.contains(&model));
        assert!(openai.contains(&other));
        assert!(
            view.plan(
                &model,
                &declared[0],
                view.all_account_scope(),
                &Default::default()
            )
            .is_err()
        );
        assert!(
            view.plan_provider_endpoint(
                &ProviderKind::new("p-team-a").unwrap(),
                Some(&UpstreamModelId::new("chat-v2").unwrap()),
                &declared[0],
                scope.clone(),
                &Default::default()
            )
            .is_err()
        );
    }
}

#[test]
fn unbound_keys_and_withdrawn_platforms_cannot_claim_or_pass_through_plugin_names() {
    use gateway_core::account::ProviderAccountId;
    let snapshot = platform_snapshot();
    let withdrawn = snapshot.clone().with_extensions(None);
    let scope = |key| {
        snapshot
            .client_policy(&ClientApiKeyId::new(key).unwrap())
            .unwrap()
            .account_scope()
    };
    let all = scope("key_all");
    let first = scope("key_first");
    let split = scope("key_split");
    let disabled = scope("key_disabled");
    let a = ProviderAccountId::new("acct_a").unwrap();
    let native = ProviderKind::new("alpha").unwrap();
    assert!(!all.allows(&a));
    assert!(all.provider_kinds().iter().eq([&native]));
    assert!(first.allows(&a));
    assert!(split.allows(&a));
    assert!(split.groups_for_model(&a, "chat-v2").next().is_none());
    assert!(!disabled.allows(&a));
    assert!(snapshot.public_models_for_scope(disabled).is_empty());
    assert_eq!(
        snapshot.public_models_for_scope(split),
        [PublicModelId::new("p-team-b/chat").unwrap()]
    );
    assert!(!first.allows(&ProviderAccountId::new("acct_b").unwrap()));
    assert_eq!(
        snapshot.public_models_for_scope(all),
        [PublicModelId::new("listed-model").unwrap()]
    );
    for name in [
        "p-team-a/chat",
        "chain",
        "short",
        "p-team-b/chat",
        "p-missing/chat",
        "unavailable",
    ] {
        let model = PublicModelId::new(name).unwrap();
        let reachable = matches!(name, "p-team-a/chat" | "chain" | "short");
        let operation = super::operation();
        assert_eq!(
            snapshot.contains_public_model_for_scope(&model, first),
            reachable
        );
        assert_eq!(
            snapshot
                .plan(&model, &operation, first.clone(), &Default::default())
                .is_ok(),
            reachable
        );
        for (view, scope) in [(&snapshot, all), (&withdrawn, first)] {
            assert!(!view.contains_public_model_for_scope(&model, scope));
            assert!(!view.allows_public_model_for_account(&model, scope, &a));
            assert!(
                view.plan(&model, &operation, scope.clone(), &Default::default())
                    .is_err()
            );
            assert!(
                view.plan_provider_endpoint(
                    &native,
                    Some(&UpstreamModelId::new(name).unwrap()),
                    &operation,
                    scope.clone(),
                    &Default::default()
                )
                .is_err()
            );
        }
    }
}

fn alias(id: &str, target: &str) -> ContributedModelAlias {
    ContributedModelAlias {
        owner: "test-plugin".into(),
        id: PublicModelId::new(id).unwrap(),
        provider: ProviderKind::new("alpha").unwrap(),
        target: UpstreamModelId::new(target).unwrap(),
    }
}

fn compile_aliases(
    aliases: Vec<ContributedModelAlias>,
) -> Result<gateway_core::routing::RuntimeSnapshot, RuntimeSnapshotCompileError> {
    let facts = SnapshotFacts::new(
        revision(1),
        revision(1),
        SettingsValues::new(
            3,
            "smart",
            BTreeMap::from([("configured".into(), "upstream-model".into())]),
            None,
            None,
        ),
        vec![],
        vec![],
        vec![SnapshotProviderAccountFacts::new(
            gateway_core::account::ProviderAccountId::new("acct_alias").unwrap(),
            "alpha",
        )],
        vec![],
    );
    block_on(
        RuntimeSnapshotCompiler::new(
            Arc::new(TestSnapshotStore::new(Ok(facts))),
            Arc::new(PublishingCatalog {
                generation: AtomicU64::new(1),
                queries: AtomicUsize::new(1),
                ..Default::default()
            }),
        )
        .with_extensions(Arc::new(AliasPreparation(ExtensionSetReference::new(
            ExtensionSetId::new("alias-generation".into()).unwrap(),
            Arc::new(AliasLease(aliases)),
        ))))
        .compile(),
    )
}

#[test]
fn failed_alias_cannot_fall_through_to_static_mapping_or_block_unrelated_models() {
    use gateway_core::{runtime::RuntimeSnapshotHandle, validation::RoutingError};
    struct Failed;
    impl ExtensionSetLease for Failed {
        fn is_ready(&self) -> bool {
            true
        }
        fn failed_owners(&self) -> std::collections::BTreeSet<&str> {
            ["test-plugin"].into()
        }
    }
    let configured = PublicModelId::new("configured").unwrap();
    let native = PublicModelId::new("upstream-model").unwrap();
    let initial = compile_aliases(vec![alias("configured", "other-target")]).unwrap();
    let snapshots = RuntimeSnapshotHandle::new(initial);
    let base = compile_aliases(vec![]).unwrap();
    snapshots.publish(
        base.clone()
            .with_extensions(Some(ExtensionSetReference::new(
                ExtensionSetId::new("failed".into()).unwrap(),
                Arc::new(Failed),
            ))),
    );
    let current = snapshots.acquire().unwrap();
    let plan = |model| {
        current.plan(
            model,
            &super::operation(),
            current.all_account_scope(),
            &Default::default(),
        )
    };
    assert!(matches!(
        plan(&configured),
        Err(RoutingError::NoCapableProvider { .. })
    ));
    assert!(plan(&native).is_ok());
    snapshots.publish(base);
    let recovered = snapshots.acquire().unwrap();
    assert!(
        recovered
            .plan(
                &configured,
                &super::operation(),
                recovered.all_account_scope(),
                &Default::default()
            )
            .is_ok()
    );
    assert!(plan(&configured).is_err());
}

#[test]
fn contributed_alias_uses_the_same_target_for_listing_profiles_and_routing() {
    let mut shadowed = alias("plugin-model", "unrelated-model");
    shadowed.provider = ProviderKind::new("other").unwrap();
    let snapshot =
        compile_aliases(vec![alias("plugin-model", "upstream-model"), shadowed]).unwrap();
    let model = PublicModelId::new("plugin-model").unwrap();
    let provider = ProviderKind::new("alpha").unwrap();
    assert!(
        snapshot
            .public_models_for_scope(&snapshot.all_account_scope())
            .contains(&model)
    );
    assert!(snapshot.contains_public_model_for_scope(&model, &snapshot.all_account_scope()));
    let profiles = snapshot.public_model_profiles_for_provider(&provider);
    let alias_profile = profiles
        .iter()
        .find(|profile| profile.model() == &model)
        .unwrap();
    let native_profile = profiles
        .iter()
        .find(|profile| profile.model().as_str() == "upstream-model")
        .unwrap();
    assert_eq!(alias_profile.presentation(), native_profile.presentation());
    let plan = snapshot
        .plan(
            &model,
            &super::operation(),
            snapshot.all_account_scope(),
            &Default::default(),
        )
        .unwrap();
    assert_eq!(plan.candidates()[0].provider(), &provider);
    assert_eq!(
        plan.candidates()[0].upstream_model().unwrap().as_str(),
        "upstream-model"
    );
}

#[test]
fn contributed_alias_business_data_does_not_block_publication_or_native_routing() {
    let mut unknown_provider = alias("plugin-model", "upstream-model");
    unknown_provider.provider = ProviderKind::new("unregistered").unwrap();
    for aliases in [
        vec![alias("upstream-model", "upstream-model")],
        vec![alias("configured", "upstream-model")],
        vec![alias("plugin-model", "configured")],
        vec![alias("plugin-model", "missing")],
        vec![alias("plugin-model", "plugin-model")],
        vec![unknown_provider],
        vec![
            alias("plugin-model", "other"),
            alias("other", "plugin-model"),
        ],
        vec![
            alias("plugin-model", "upstream-model"),
            alias("plugin-model", "upstream-model"),
        ],
    ] {
        let count = aliases.len();
        let handle =
            gateway_core::runtime::RuntimeSnapshotHandle::new(compile_aliases(vec![]).unwrap());
        handle.publish(
            compile_aliases(aliases).expect("plugin business data must not prevent publication"),
        );
        let snapshot = handle.acquire().unwrap();
        assert_eq!(snapshot.extensions().unwrap().model_aliases().len(), count);
        let native = PublicModelId::new("upstream-model").unwrap();
        assert!(snapshot.contains_public_model_for_scope(&native, &snapshot.all_account_scope()));
        let plan = snapshot
            .plan(
                &native,
                &super::operation(),
                snapshot.all_account_scope(),
                &Default::default(),
            )
            .unwrap();
        assert_eq!(plan.candidates()[0].provider().as_str(), "alpha");
        assert_eq!(
            plan.candidates()[0].upstream_model().unwrap().as_str(),
            "upstream-model"
        );
    }
}

#[test]
fn contributed_alias_is_resolved_once_and_preserves_the_first_matching_entry() {
    let snapshot = compile_aliases(vec![
        alias("duplicate", "first-target"),
        alias("duplicate", "upstream-model"),
        alias("self", "self"),
        alias("left", "right"),
        alias("right", "left"),
        alias("configured", "plugin-target"),
        alias("to-configured", "configured"),
    ])
    .unwrap();
    assert_eq!(snapshot.mapped_model("duplicate"), "first-target");
    assert_eq!(snapshot.mapped_model("self"), "self");
    assert_eq!(snapshot.mapped_model("left"), "right");
    assert_eq!(snapshot.mapped_model("right"), "left");
    assert_eq!(snapshot.mapped_model("configured"), "plugin-target");
    assert_eq!(snapshot.mapped_model("to-configured"), "configured");
}

#[test]
fn contributed_alias_unknown_provider_is_a_request_routing_error() {
    let mut unknown_provider = alias("plugin-model", "upstream-model");
    unknown_provider.provider = ProviderKind::new("unregistered").unwrap();
    let snapshot = compile_aliases(vec![unknown_provider]).unwrap();
    let model = PublicModelId::new("plugin-model").unwrap();
    assert!(!snapshot.contains_public_model_for_scope(&model, &snapshot.all_account_scope()));
    assert!(
        snapshot
            .plan(
                &model,
                &super::operation(),
                snapshot.all_account_scope(),
                &Default::default(),
            )
            .is_err()
    );
}

impl ExtensionPreparationPort for CountingExtensionPreparation {
    fn prepare(
        &self,
        _: ConfigRevision,
    ) -> BoxFuture<'_, Result<ExtensionSetReference, ExtensionPreparationError>> {
        let sequence = self.prepares.fetch_add(1, Ordering::SeqCst) + 1;
        let lease = Arc::new(TestExtensionLease {
            drops: Arc::clone(&self.drops),
        });
        Box::pin(async move {
            Ok(ExtensionSetReference::new(
                ExtensionSetId::new(format!("prepared-{sequence}")).unwrap(),
                lease,
            ))
        })
    }
}

enum TestCatalog {
    NoProviders,
    Unavailable,
    Empty,
    Discovery,
}

impl ProviderCatalogPort for TestCatalog {
    fn is_direct_account(&self, provider: &ProviderKind, kind: &str) -> bool {
        provider.as_str() == "alpha" && kind == "oauth"
    }

    fn catalog_generations(&self) -> BTreeMap<ProviderKind, ProviderCatalogGeneration> {
        match self {
            Self::NoProviders => BTreeMap::new(),
            Self::Unavailable | Self::Empty | Self::Discovery => catalog_generations(0),
        }
    }

    fn query_model_capabilities(
        &self,
        _: &ProviderKind,
    ) -> BoxFuture<'_, Result<Vec<ProviderModelCapabilities>, ProviderCatalogUnavailable>> {
        Box::pin(async move {
            match self {
                Self::NoProviders | Self::Unavailable => Err(ProviderCatalogUnavailable),
                Self::Empty => Ok(Vec::new()),
                Self::Discovery => Ok(vec![ProviderModelCapabilities::new(
                    UpstreamModelId::new("listed-model").expect("model"),
                    ModelCapabilities::new(
                        std::collections::BTreeSet::from([OperationKind::Generate]),
                        None,
                    ),
                )]),
            }
        })
    }

    fn model_catalog_is_exhaustive(&self, _: &ProviderKind) -> bool {
        !matches!(self, Self::Discovery)
    }
}

struct MixedCatalog {
    xai_available: bool,
}

impl ProviderCatalogPort for MixedCatalog {
    fn catalog_generations(&self) -> BTreeMap<ProviderKind, ProviderCatalogGeneration> {
        ["openai", "xai", "antigravity"]
            .into_iter()
            .map(|provider| {
                (
                    ProviderKind::new(provider).unwrap(),
                    ProviderCatalogGeneration::new(1),
                )
            })
            .collect()
    }

    fn model_catalog_is_exhaustive(&self, provider: &ProviderKind) -> bool {
        provider.as_str() != "openai"
    }

    fn query_model_capabilities(
        &self,
        provider: &ProviderKind,
    ) -> BoxFuture<'_, Result<Vec<ProviderModelCapabilities>, ProviderCatalogUnavailable>> {
        let model = match provider.as_str() {
            "openai" => "gpt-5.5",
            "xai" if self.xai_available => "grok-4.7",
            "antigravity" => "gemini-model",
            _ => return Box::pin(async { Err(ProviderCatalogUnavailable) }),
        };
        let protocol = if provider.as_str() == "antigravity" {
            "genai"
        } else {
            "openai"
        };
        Box::pin(async move {
            Ok([model, "shared-model"]
                .into_iter()
                .map(|model| {
                    ProviderModelCapabilities::new(
                        UpstreamModelId::new(model).unwrap(),
                        super::capabilities()
                            .with_generation_protocol(protocol)
                            .with_translated_generation_protocols(["chat_completions"]),
                    )
                })
                .collect())
        })
    }
}

fn mixed_catalog_snapshot() -> gateway_core::routing::RuntimeSnapshot {
    mixed_catalog_snapshot_with_xai(true)
}

fn mixed_catalog_snapshot_with_xai(xai_available: bool) -> gateway_core::routing::RuntimeSnapshot {
    let facts = SnapshotFacts::new(
        revision(1),
        revision(1),
        super::settings(),
        vec![],
        vec![],
        ["openai", "xai", "antigravity"]
            .into_iter()
            .map(|provider| {
                SnapshotProviderAccountFacts::new(
                    gateway_core::account::ProviderAccountId::new(format!("acct_{provider}"))
                        .unwrap(),
                    provider,
                )
            })
            .collect(),
        vec![],
    );
    block_on(
        RuntimeSnapshotCompiler::new(
            Arc::new(TestSnapshotStore::new(Ok(facts))),
            Arc::new(MixedCatalog { xai_available }),
        )
        .compile(),
    )
    .unwrap()
}

fn catalog_generations(generation: u64) -> BTreeMap<ProviderKind, ProviderCatalogGeneration> {
    BTreeMap::from([(
        ProviderKind::new("alpha").expect("provider"),
        ProviderCatalogGeneration::new(generation),
    )])
}

impl ProviderCatalogPort for PublishingCatalog {
    fn prepare_registry(&self, snapshot: &gateway_core::routing::RuntimeSnapshot) {
        let provider = ProviderKind::new("alpha").unwrap();
        let model = PublicModelId::new("upstream-model").unwrap();
        assert!(
            snapshot
                .registry()
                .resolve_model(&provider, &model)
                .is_some()
        );
        self.bindings
            .lock()
            .unwrap()
            .push(snapshot.extensions().map(|set| set.id().clone()));
    }

    fn catalog_generations(&self) -> BTreeMap<ProviderKind, ProviderCatalogGeneration> {
        catalog_generations(self.generation.load(Ordering::SeqCst))
    }

    fn query_model_capabilities(
        &self,
        _: &ProviderKind,
    ) -> BoxFuture<'_, Result<Vec<ProviderModelCapabilities>, ProviderCatalogUnavailable>> {
        Box::pin(async move {
            if self.queries.fetch_add(1, Ordering::SeqCst) == 0 {
                self.generation.store(1, Ordering::SeqCst);
            }
            Ok(vec![
                ProviderModelCapabilities::new(
                    UpstreamModelId::new("upstream-model").expect("model"),
                    ModelCapabilities::new(
                        std::collections::BTreeSet::from([OperationKind::Generate]),
                        None,
                    ),
                )
                .with_presentation(ModelPresentation::new(
                    Some("Upstream Model".to_owned()),
                    None,
                )),
            ])
        })
    }
}

#[test]
fn group_model_access_requires_a_common_group_for_account_and_mapped_model() {
    use gateway_core::{
        account::{AccountModelAccess, AccountModelAccessMode, ProviderAccountId},
        routing::AccountGroupId,
        validation::RoutingError,
    };
    let group = |n| AccountGroupId::new(format!("grp_{n:032x}")).unwrap();
    let account = |id| ProviderAccountId::new(id).unwrap();
    let policy = |mode, models: &[&str]| {
        AccountModelAccess::new(mode, models.iter().map(|id| (*id).to_owned()).collect()).unwrap()
    };
    let (a, b, shared) = (account("acct_a"), account("acct_b"), account("acct_shared"));
    let (first, second, disabled) = (group(1), group(2), group(3));
    let key = ClientApiKeyId::new("key_groups").unwrap();
    let facts = SnapshotFacts::new(
        revision(1),
        revision(1),
        SettingsValues::new(
            3,
            "smart",
            [("alias".into(), "listed-model".into())].into(),
            None,
            None,
        ),
        vec![SnapshotClientPolicyFacts::new(
            key.clone(),
            PlaintextClientApiKey::new("sk_groups").unwrap(),
            vec![first.clone(), second.clone(), disabled.clone()],
            RateLimits::unlimited(),
        )],
        vec![
            SnapshotAccountGroupFacts::new(first.clone(), "First".into(), true)
                .with_model_access(policy(AccountModelAccessMode::Allowlist, &["listed-model"])),
            SnapshotAccountGroupFacts::new(second.clone(), "Second".into(), true)
                .with_model_access(policy(
                    AccountModelAccessMode::Denylist,
                    &["listed-model", "blocked"],
                )),
            SnapshotAccountGroupFacts::new(disabled.clone(), "Disabled".into(), false),
        ],
        vec![
            SnapshotProviderAccountFacts::new(a.clone(), "alpha"),
            SnapshotProviderAccountFacts::new(b.clone(), "alpha"),
            SnapshotProviderAccountFacts::new(shared.clone(), "alpha").with_model_access(policy(
                AccountModelAccessMode::Allowlist,
                &["listed-model", "image-model"],
            )),
        ],
        vec![
            SnapshotAccountGroupMemberFacts::new(first.clone(), a.clone()),
            SnapshotAccountGroupMemberFacts::new(second.clone(), b.clone()),
            SnapshotAccountGroupMemberFacts::new(first.clone(), shared.clone()),
            SnapshotAccountGroupMemberFacts::new(second.clone(), shared.clone()),
            SnapshotAccountGroupMemberFacts::new(disabled.clone(), b.clone()),
        ],
    );
    let snapshot = block_on(
        RuntimeSnapshotCompiler::new(
            Arc::new(TestSnapshotStore::new(Ok(facts))),
            Arc::new(TestCatalog::Discovery),
        )
        .compile(),
    )
    .unwrap();
    let scope = snapshot.client_policy(&key).unwrap().account_scope();
    let alias = PublicModelId::new("alias").unwrap();
    let plan = snapshot
        .plan(
            &alias,
            &super::operation(),
            Arc::clone(scope),
            &Default::default(),
        )
        .unwrap();
    let candidate = &plan.candidates()[0];
    assert_eq!(candidate.upstream_model().unwrap().as_str(), "listed-model");
    assert!(candidate.account_scope().allows_model(&a, "listed-model"));
    assert!(!candidate.account_scope().allows_model(&b, "listed-model"));
    assert!(scope.allows_model(&b, "other"));
    assert!(scope.allows_model(&shared, "listed-model"));
    assert!(scope.allows_model(&shared, "image-model"));
    assert!(!scope.allows_model(&shared, "other"));
    assert!(!scope.allows_unidentified_model(&b));
    assert!(scope.groups_deny_model(None));
    assert!(snapshot.contains_public_model_for_scope(&alias, scope));
    let b_only = scope.restricted_to(&Default::default(), &[b.clone()].into());
    assert!(!snapshot.public_models_for_scope(&b_only).contains(&alias));
    assert!(!snapshot.contains_public_model_for_scope(&alias, &b_only));
    assert!(!snapshot.allows_public_model_for_account(&alias, scope, &b));
    let blocked = PublicModelId::new("blocked").unwrap();
    assert!(matches!(
        snapshot.plan(
            &blocked,
            &super::operation(),
            Arc::clone(scope),
            &Default::default()
        ),
        Err(RoutingError::GroupModelDenied)
    ));
    assert!(matches!(
        snapshot.plan_provider_endpoint(
            &ProviderKind::new("alpha").unwrap(),
            Some(&UpstreamModelId::new("blocked").unwrap()),
            &super::operation(),
            Arc::clone(scope),
            &Default::default()
        ),
        Err(RoutingError::GroupModelDenied)
    ));
    assert!(snapshot.all_account_scope().allows_model(&b, "blocked"));
    assert!(snapshot.all_account_scope().allows_unidentified_model(&b));
    assert_eq!(
        snapshot.upstream_models_for_group(&second),
        ["image-model", "listed-model"].map(|id| UpstreamModelId::new(id).unwrap())
    );
    assert_eq!(
        snapshot.upstream_models_for_group(&disabled),
        vec![UpstreamModelId::new("listed-model").unwrap()]
    );
    assert!(snapshot.upstream_models_for_group(&group(4)).is_empty());

    // 第二组允许此模型，但适配器只绑定到第一组的账号
    let adapted = PublicModelId::new("adapter-only").unwrap();
    let scope = Arc::clone(scope);
    let snapshot = snapshot.with_extensions(Some(ExtensionSetReference::new(
        ExtensionSetId::new("group-adapter".into()).unwrap(),
        Arc::new(ModelLease(vec![gateway_core::routing::ContributedModel {
            owner: "fixture".into(),
            protocol: "openai".into(),
            id: adapted.clone(),
            provider: ProviderKind::new("alpha").unwrap(),
            accounts: Arc::new([a].into()),
            capabilities: super::capabilities(),
            presentation: ModelPresentation::new(Some("Adapter".into()), None),
        }])),
    )));
    assert!(!snapshot.contains_public_model_for_scope(&adapted, &scope));
    assert!(
        snapshot
            .plan(&adapted, &super::operation(), scope, &Default::default())
            .is_err()
    );
    let upstream = UpstreamModelId::new("adapter-only").unwrap();
    assert!(
        snapshot
            .upstream_models_for_group(&first)
            .contains(&upstream)
    );
    assert!(
        !snapshot
            .upstream_models_for_group(&second)
            .contains(&upstream)
    );
}

#[test]
fn compiler_should_reject_revision_changed_during_consistent_read() {
    let store = Arc::new(SequencedSnapshotStore {
        facts: vec![facts(1, 2)],
        loads: AtomicUsize::new(0),
        current_revision: revision(2),
    });
    let compiler = compiler(store.clone());

    let error = block_on(compiler.compile()).expect_err("revision drift must fail closed");

    assert_eq!(error, RuntimeSnapshotCompileError::RevisionChanged);
    assert_eq!(store.loads.load(Ordering::SeqCst), 4);
}

#[test]
fn compiler_reloads_complete_facts_after_revision_changes_during_read() {
    let store = Arc::new(SequencedSnapshotStore {
        facts: vec![facts(1, 2), facts(2, 2)],
        loads: AtomicUsize::new(0),
        current_revision: revision(2),
    });

    let snapshot = block_on(compiler(store.clone()).compile()).expect("latest consistent facts");

    assert_eq!(snapshot.revision(), revision(2));
    assert_eq!(store.loads.load(Ordering::SeqCst), 2);
}

#[test]
fn compiler_reloads_revision_changed_after_extension_preparation() {
    let drops = Arc::new(AtomicUsize::new(0));
    let extensions = Arc::new(CountingExtensionPreparation {
        prepares: AtomicUsize::new(0),
        drops: Arc::clone(&drops),
    });
    let compiler = RuntimeSnapshotCompiler::new(
        Arc::new(SequencedSnapshotStore {
            facts: vec![facts(1, 1), facts(2, 2)],
            loads: AtomicUsize::new(0),
            current_revision: revision(2),
        }),
        Arc::new(TestCatalog::Empty),
    )
    .with_extensions(extensions.clone());

    let snapshot = block_on(compiler.compile()).expect("latest prepared snapshot");

    assert_eq!(snapshot.revision(), revision(2));
    assert_eq!(snapshot.extensions().unwrap().id().as_str(), "prepared-2");
    assert_eq!(extensions.prepares.load(Ordering::SeqCst), 2);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    drop(snapshot);
    assert_eq!(drops.load(Ordering::SeqCst), 2);
}

#[test]
fn compiler_rechecks_revision_when_extension_preparation_rejects_stale_facts() {
    struct RacingPreparation {
        store: Arc<TestSnapshotStore>,
        changes: usize,
        calls: AtomicUsize,
    }

    impl ExtensionPreparationPort for RacingPreparation {
        fn prepare(
            &self,
            _: ConfigRevision,
        ) -> BoxFuture<'_, Result<ExtensionSetReference, ExtensionPreparationError>> {
            Box::pin(async move {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                if self.changes == 0 || call < self.changes {
                    if self.changes != 0 {
                        let next = u64::try_from(call).unwrap() + 2;
                        *self.store.facts.lock().unwrap() = Ok(facts(next, next));
                        *self.store.current_revision.lock().unwrap() = Ok(revision(next));
                    }
                    return Err(ExtensionPreparationError);
                }
                Ok(ExtensionSetReference::new(
                    ExtensionSetId::new("ready".to_owned()).unwrap(),
                    Arc::new(AliasLease(vec![])),
                ))
            })
        }
    }

    for (changes, expected_calls) in [(0, 1), (1, 2), (4, 4)] {
        let store = Arc::new(TestSnapshotStore::new(Ok(facts(1, 1))));
        let extensions = Arc::new(RacingPreparation {
            store: store.clone(),
            changes,
            calls: AtomicUsize::new(0),
        });
        let compiler = RuntimeSnapshotCompiler::new(store, Arc::new(TestCatalog::Empty))
            .with_extensions(extensions.clone());

        let result = block_on(compiler.compile());

        match changes {
            0 => assert_eq!(
                result.unwrap_err(),
                RuntimeSnapshotCompileError::ExtensionsUnavailable
            ),
            1 => assert_eq!(result.unwrap().revision(), revision(2)),
            _ => assert_eq!(
                result.unwrap_err(),
                RuntimeSnapshotCompileError::RevisionChanged
            ),
        }
        assert_eq!(extensions.calls.load(Ordering::SeqCst), expected_calls);
    }
}

#[test]
fn compiler_accepts_unlimited_default_account_concurrency() {
    let facts = SnapshotFacts::new(
        revision(1),
        revision(1),
        SettingsValues::new(0, "smart", BTreeMap::new(), None, None),
        Vec::new(),
        Vec::new(),
        vec![SnapshotProviderAccountFacts::new(
            gateway_core::account::ProviderAccountId::new("acct_unlimited").expect("account"),
            "alpha",
        )],
        Vec::new(),
    );
    let compiler = RuntimeSnapshotCompiler::new(
        Arc::new(TestSnapshotStore::new(Ok(facts))),
        Arc::new(TestCatalog::Unavailable),
    );
    let snapshot = block_on(compiler.compile()).expect("compile unlimited default");
    let plan = snapshot
        .plan(
            &PublicModelId::new("any-model").expect("model"),
            &super::operation(),
            snapshot.all_account_scope(),
            &Default::default(),
        )
        .expect("plan request");
    assert_eq!(
        plan.account_selection_policy().max_concurrent_per_account(),
        gateway_core::account::AccountConcurrency::Unlimited
    );
}

#[test]
fn compiled_plans_keep_their_scheduling_config_after_a_new_snapshot_is_built() {
    use gateway_core::account::{QuotaResetConfig, SmartSchedulingConfig};
    let configs = [
        SmartSchedulingConfig::default(),
        SmartSchedulingConfig::new([0.0, 2.0, 1.0, 0.5, 1.2, 2.3]).unwrap(),
    ];
    let windows = [
        QuotaResetConfig::default(),
        QuotaResetConfig::new([0.0, 1.5, 0.0], 30).unwrap(),
    ];
    let mut plans = Vec::new();
    for (index, config) in configs.into_iter().enumerate() {
        let facts = SnapshotFacts::new(
            revision(index as u64 + 1),
            revision(index as u64 + 1),
            SettingsValues::new(3, "smart", BTreeMap::new(), None, None)
                .with_smart_scheduling(config)
                .with_quota_reset_window_weights(windows[index])
                .with_openai_guardian_reserved_concurrency(index as u32),
            vec![],
            vec![],
            vec![SnapshotProviderAccountFacts::new(
                gateway_core::account::ProviderAccountId::new("acct_config").unwrap(),
                "alpha",
            )],
            vec![],
        );
        let compiler = RuntimeSnapshotCompiler::new(
            Arc::new(TestSnapshotStore::new(Ok(facts))),
            Arc::new(TestCatalog::Unavailable),
        );
        let snapshot = block_on(compiler.compile()).unwrap();
        plans.push(
            snapshot
                .plan(
                    &PublicModelId::new("any-model").unwrap(),
                    &super::operation(),
                    snapshot.all_account_scope(),
                    &Default::default(),
                )
                .unwrap(),
        );
    }
    for (index, (plan, config)) in plans.iter().zip(configs).enumerate() {
        assert_eq!(
            plan.account_selection_policy()
                .openai_guardian_reserved_concurrency(),
            index as u32
        );
        assert_eq!(plan.account_selection_policy().smart_scheduling(), config);
        assert_eq!(
            plan.account_selection_policy().quota_reset_window_weights(),
            windows[index]
        );
    }
}

#[test]
fn withdrawn_provider_keeps_accounts_without_becoming_a_route_or_expanding_group_scope() {
    use gateway_core::{
        account::ProviderAccountId,
        error::RoutingError,
        routing::{AccountGroupId, RoutingContext},
    };

    let retired = ProviderKind::new("retired").unwrap();
    let retired_account = ProviderAccountId::new("acct_retired").unwrap();
    let active_account = ProviderAccountId::new("acct_active").unwrap();
    let group = AccountGroupId::new("grp_00000000000000000000000000000001").unwrap();
    let model = PublicModelId::new("listed-model").unwrap();
    for restricted in [false, true] {
        let facts = SnapshotFacts::new(
            revision(1),
            revision(1),
            SettingsValues::new(
                3,
                "smart",
                BTreeMap::from([("alias".into(), "listed-model".into())]),
                None,
                None,
            ),
            vec![SnapshotClientPolicyFacts::new(
                ClientApiKeyId::new("key_retired").unwrap(),
                PlaintextClientApiKey::new("sk_retired_test").unwrap(),
                if restricted {
                    vec![group.clone()]
                } else {
                    vec![]
                },
                RateLimits::unlimited(),
            )],
            vec![SnapshotAccountGroupFacts::new(
                group.clone(),
                "Retired".into(),
                true,
            )],
            vec![
                SnapshotProviderAccountFacts::new(retired_account.clone(), "retired"),
                SnapshotProviderAccountFacts::new(active_account.clone(), "alpha"),
            ],
            vec![SnapshotAccountGroupMemberFacts::new(
                group.clone(),
                retired_account.clone(),
            )],
        );
        let snapshot = block_on(
            RuntimeSnapshotCompiler::new(
                Arc::new(TestSnapshotStore::new(Ok(facts))),
                Arc::new(TestCatalog::Discovery),
            )
            .compile(),
        )
        .unwrap();
        let scope = snapshot
            .client_policies()
            .next()
            .unwrap()
            .account_scope()
            .clone();
        assert!(scope.allows(&retired_account));
        assert_eq!(scope.allows(&active_account), !restricted);
        assert!(snapshot.public_models_for_provider(&retired).is_empty());
        let plan = snapshot.plan(
            &model,
            &super::operation(),
            scope.clone(),
            &Default::default(),
        );
        if restricted {
            assert!(matches!(plan, Err(RoutingError::NoCapableProvider { .. })));
            assert!(snapshot.public_models_for_scope(&scope).is_empty());
        } else {
            let plan = plan.unwrap();
            assert_eq!(plan.candidates().len(), 1);
            assert_eq!(plan.candidates()[0].provider().as_str(), "alpha");
        }
        let forced = RoutingContext {
            required_provider: Some(retired.clone()),
            ..Default::default()
        };
        assert!(matches!(
            snapshot.plan(&model, &super::operation(), scope.clone(), &forced),
            Err(RoutingError::NoCapableProvider { .. })
        ));
        assert!(matches!(
            snapshot.plan_provider_endpoint(&retired, None, &super::operation(), scope, &forced),
            Err(RoutingError::NoCapableProviderEndpoint { .. })
        ));
    }
}

#[test]
fn prompt_rules_are_selected_once_by_upstream_and_keep_global_order() {
    let snapshot = super::snapshot();
    let plan_for = |rules| {
        let configured = snapshot
            .with_settings(&snapshot.settings().clone().with_prompt_rewrite_rules(rules))
            .unwrap();
        configured
            .plan(
                &PublicModelId::new("gpt-5.4").unwrap(),
                &super::operation(),
                configured.all_account_scope(),
                &Default::default(),
            )
            .unwrap()
    };
    let openai = ProviderKind::new("openai").unwrap();
    let agy = ProviderKind::new("antigravity").unwrap();
    let xai = ProviderKind::new("xai").unwrap();
    let scoped = |targets, prefix| {
        serde_json::from_value(
            serde_json::json!({"name": "客户端身份", "providers": targets, "matchMode":"prefix", "pattern": prefix, "replacement": ""}),
        )
        .unwrap()
    };
    let only_agy = plan_for(vec![scoped(vec!["antigravity"], "example"); 20]);
    assert!(only_agy.prompt_rewrite_rules(&openai).is_none());
    let selected = only_agy.prompt_rewrite_rules(&agy).unwrap();
    assert_eq!(
        selected.replace_prefix("example suffix").as_deref(),
        Some(" suffix")
    );
    assert!(Arc::ptr_eq(
        &selected,
        &only_agy.prompt_rewrite_rules(&agy).unwrap()
    ));

    let mixed = plan_for(vec![
        scoped(vec![], "shared first"),
        scoped(vec!["xai", "antigravity"], "shared"),
        scoped(vec![], "sh"),
    ]);
    for provider in [&agy, &xai] {
        let rules = mixed.prompt_rewrite_rules(provider).unwrap();
        assert_eq!(rules.replace_prefix("shared first!").as_deref(), Some("!"));
        assert_eq!(
            rules.replace_prefix("shared second").as_deref(),
            Some(" second")
        );
    }
    let global = mixed.prompt_rewrite_rules(&openai).unwrap();
    assert_eq!(
        global.replace_prefix("shared second").as_deref(),
        Some("ared second")
    );
}

#[test]
fn prompt_rewrite_invalid_regex_cannot_replace_a_working_snapshot() {
    let snapshot = super::snapshot();
    let rules = serde_json::from_value(serde_json::json!([{
        "name":"DSH", "matchMode":"regex", "pattern":"[", "replacement":""
    }]))
    .unwrap();
    assert!(
        snapshot
            .with_settings(&snapshot.settings().clone().with_prompt_rewrite_rules(rules))
            .is_err()
    );
}

#[test]
fn routing_plans_share_frozen_pricing_after_a_new_snapshot_is_published() {
    use gateway_core::{metering::PricingOverrides, runtime::RuntimeSnapshotHandle};
    let prices = |bps| -> Arc<PricingOverrides> {
        Arc::new(
            serde_json::from_value(serde_json::json!({"openai":{"gpt-5.5":{
                "multiplierBps":bps,"bands":{}
            }}}))
            .unwrap(),
        )
    };
    let original = prices(12500);
    let snapshot = super::snapshot();
    let handle = RuntimeSnapshotHandle::new(
        snapshot
            .with_settings(&snapshot.settings().clone().with_pricing(original.clone()))
            .unwrap(),
    );
    let frozen = handle.acquire().unwrap();
    let plan = |snapshot: &gateway_core::routing::RuntimeSnapshot| {
        snapshot
            .plan(
                &PublicModelId::new("gpt-5.4").unwrap(),
                &super::operation(),
                snapshot.all_account_scope(),
                &gateway_core::routing::RoutingContext::default(),
            )
            .unwrap()
    };
    let old_plan = plan(&frozen);
    handle.publish(
        snapshot
            .with_settings(&snapshot.settings().clone().with_pricing(prices(20000)))
            .unwrap(),
    );
    let new_plan = plan(&handle.acquire().unwrap());
    assert!(Arc::ptr_eq(&old_plan.pricing(), &original));
    assert!(Arc::ptr_eq(&plan(&frozen).pricing(), &original));
    assert_eq!(
        old_plan.pricing()["openai"]["gpt-5.5"].multiplier_bps,
        12500
    );
    assert_eq!(
        new_plan.pricing()["openai"]["gpt-5.5"].multiplier_bps,
        20000
    );
}

#[test]
fn compiler_should_preserve_passthrough_when_provider_catalog_is_unavailable() {
    let compiler = RuntimeSnapshotCompiler::new(
        Arc::new(TestSnapshotStore::new(Ok(facts(3, 3)))),
        Arc::new(TestCatalog::Unavailable),
    );

    let snapshot = block_on(compiler.compile()).expect("compile snapshot");
    let provider = ProviderKind::new("alpha").expect("provider");

    assert_eq!(snapshot.revision().get(), 3);
    assert!(snapshot.contains_public_model_for_provider(
        &PublicModelId::new("unknown-upstream-model").expect("model"),
        &provider,
    ));
    assert_eq!(snapshot.mapped_model("public-model"), "upstream-model");
    assert_eq!(snapshot.client_policies().count(), 1);
}

#[test]
fn discovery_catalog_should_not_reject_an_unlisted_model() {
    let compiler = RuntimeSnapshotCompiler::new(
        Arc::new(TestSnapshotStore::new(Ok(facts(3, 3)))),
        Arc::new(TestCatalog::Discovery),
    );
    let snapshot = block_on(compiler.compile()).expect("compile discovery catalog");
    let provider = ProviderKind::new("alpha").expect("provider");
    let snapshot = snapshot.with_account_directory(Arc::new(
        gateway_core::routing::RuntimeAccountDirectory::new(BTreeMap::from([(
            gateway_core::account::ProviderAccountId::new("acct_discovery").expect("account"),
            gateway_core::routing::RuntimeAccount::new(provider.clone(), Default::default()),
        )])),
    ));
    let model = PublicModelId::new("unknown-upstream-model").expect("model");
    assert!(snapshot.contains_public_model_for_provider(&model, &provider));
    snapshot
        .plan(
            &model,
            &super::operation(),
            snapshot.all_account_scope(),
            &gateway_core::routing::RoutingContext {
                required_provider: Some(provider),
                ..gateway_core::routing::RoutingContext::default()
            },
        )
        .expect("upstream decides model availability");
}

#[test]
fn mixed_catalog_should_bind_known_model_to_its_declared_provider() {
    let snapshot = mixed_catalog_snapshot();
    let model = PublicModelId::new("grok-4.7").unwrap();
    assert!(
        snapshot
            .public_models_for_scope(&snapshot.all_account_scope())
            .contains(&model)
    );

    let plan = snapshot
        .plan(
            &model,
            &super::operation(),
            snapshot.all_account_scope(),
            &Default::default(),
        )
        .unwrap();

    assert_eq!(
        plan.candidates()
            .iter()
            .map(|candidate| candidate.provider().as_str())
            .collect::<Vec<_>>(),
        ["xai"]
    );
}

#[test]
fn mixed_catalog_should_bind_the_mapped_upstream_model() {
    let snapshot = mixed_catalog_snapshot();
    let settings = snapshot
        .settings()
        .clone()
        .with_model_mappings(BTreeMap::from([(
            "public-model".to_owned(),
            "grok-4.7".to_owned(),
        )]));
    let snapshot = snapshot.with_settings(&settings).unwrap();

    let plan = snapshot
        .plan(
            &PublicModelId::new("public-model").unwrap(),
            &super::operation(),
            snapshot.all_account_scope(),
            &Default::default(),
        )
        .unwrap();

    assert_eq!(plan.candidates().len(), 1);
    assert_eq!(plan.candidates()[0].provider().as_str(), "xai");
    assert_eq!(
        plan.candidates()[0].upstream_model().unwrap().as_str(),
        "grok-4.7"
    );
}

#[test]
fn mixed_catalog_should_keep_discovery_routes_for_unlisted_models() {
    let snapshot = mixed_catalog_snapshot();
    let plan = snapshot
        .plan(
            &PublicModelId::new("unlisted-model").unwrap(),
            &super::operation(),
            snapshot.all_account_scope(),
            &Default::default(),
        )
        .unwrap();

    assert_eq!(plan.candidates().len(), 1);
    assert_eq!(plan.candidates()[0].provider().as_str(), "openai");
}

#[test]
fn mixed_catalog_should_preserve_provider_order_for_shared_models() {
    let snapshot = mixed_catalog_snapshot();
    let plan = snapshot
        .plan(
            &PublicModelId::new("shared-model").unwrap(),
            &super::operation(),
            snapshot.all_account_scope(),
            &Default::default(),
        )
        .unwrap();

    assert_eq!(
        plan.candidates()
            .iter()
            .map(|candidate| candidate.provider().as_str())
            .collect::<Vec<_>>(),
        ["openai", "xai"]
    );
}

#[test]
fn mixed_catalog_keeps_protocol_constraints_for_shared_models_and_mappings() {
    use gateway_core::operation::{GenerateRequest, Operation, ProtocolPayload};

    let snapshot = mixed_catalog_snapshot();
    let settings = snapshot
        .settings()
        .clone()
        .with_model_mappings(BTreeMap::from([
            ("alias-shared".into(), "shared-model".into()),
            ("alias-genai".into(), "gemini-model".into()),
        ]));
    let snapshot = snapshot.with_settings(&settings).unwrap();
    let scope = snapshot.all_account_scope();
    for (protocol, shared_providers, genai_providers) in [
        ("openai", vec!["openai", "xai"], vec![]),
        ("genai", vec!["antigravity"], vec!["antigravity"]),
        (
            "chat_completions",
            vec!["antigravity", "openai", "xai"],
            vec!["antigravity"],
        ),
    ] {
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(protocol, Default::default()).unwrap(),
        ));
        let metadata = snapshot.model_metadata_for_operation(&scope, &operation);
        for (name, expected) in [
            ("shared-model", &shared_providers),
            ("alias-shared", &shared_providers),
            ("gemini-model", &genai_providers),
            ("alias-genai", &genai_providers),
        ] {
            let model = PublicModelId::new(name).unwrap();
            let plan = snapshot.plan(&model, &operation, scope.clone(), &Default::default());
            let actual = plan
                .as_ref()
                .map(|plan| {
                    plan.candidates()
                        .iter()
                        .map(|candidate| candidate.provider().as_str())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            assert_eq!(&actual, expected, "{protocol}: {name}");
            assert_eq!(
                metadata.iter().any(|entry| entry.model == model),
                !expected.is_empty(),
                "{protocol}: {name}"
            );
        }
    }
}

#[test]
fn mixed_catalog_should_reject_forcing_a_model_to_another_provider() {
    let snapshot = mixed_catalog_snapshot();
    let plan = snapshot.plan(
        &PublicModelId::new("grok-4.7").unwrap(),
        &super::operation(),
        snapshot.all_account_scope(),
        &gateway_core::routing::RoutingContext {
            required_provider: Some(ProviderKind::new("openai").unwrap()),
            ..Default::default()
        },
    );

    assert!(matches!(
        plan,
        Err(gateway_core::validation::RoutingError::NoCapableProvider { .. })
    ));
}

#[test]
fn mixed_catalog_should_not_escape_a_blocked_model_provider() {
    let snapshot = mixed_catalog_snapshot();
    let plan = snapshot.plan(
        &PublicModelId::new("grok-4.7").unwrap(),
        &super::operation(),
        snapshot.all_account_scope(),
        &gateway_core::routing::RoutingContext {
            blocked_providers: std::collections::BTreeSet::from(
                [ProviderKind::new("xai").unwrap()],
            ),
            ..Default::default()
        },
    );

    assert!(matches!(
        plan,
        Err(gateway_core::validation::RoutingError::NoCapableProvider { .. })
    ));
}

#[test]
fn mixed_catalog_should_not_escape_model_capability_requirements() {
    let snapshot = mixed_catalog_snapshot();
    let plan = snapshot.plan(
        &PublicModelId::new("grok-4.7").unwrap(),
        &super::image_operation(),
        snapshot.all_account_scope(),
        &Default::default(),
    );
    assert!(matches!(
        plan,
        Err(gateway_core::validation::RoutingError::NoCapableProvider { .. })
    ));
}

#[test]
fn mixed_catalog_should_not_escape_the_authorized_account_scope() {
    let snapshot = mixed_catalog_snapshot();
    let scope = Arc::new(gateway_core::routing::FrozenAccountScope::new(
        Arc::new(gateway_core::routing::RuntimeAccountDirectory::new(
            BTreeMap::from([(
                gateway_core::account::ProviderAccountId::new("acct_openai").unwrap(),
                gateway_core::routing::RuntimeAccount::new(
                    ProviderKind::new("openai").unwrap(),
                    Default::default(),
                ),
            )]),
        )),
        gateway_core::routing::ClientRoutingScope::all_accounts(),
    ));
    let model = PublicModelId::new("grok-4.7").unwrap();
    assert!(!snapshot.contains_public_model_for_scope(&model, &scope));
    let plan = snapshot.plan(&model, &super::operation(), scope, &Default::default());
    assert!(matches!(
        plan,
        Err(gateway_core::validation::RoutingError::NoCapableProvider { .. })
    ));
}

#[test]
fn mixed_catalog_should_reject_ambiguous_models_when_xai_catalog_is_unavailable() {
    let snapshot = mixed_catalog_snapshot_with_xai(false);
    let plan = snapshot.plan(
        &PublicModelId::new("grok-4.7").unwrap(),
        &super::operation(),
        snapshot.all_account_scope(),
        &Default::default(),
    );
    assert!(matches!(
        plan,
        Err(gateway_core::validation::RoutingError::NoCapableProvider { .. })
    ));

    let plan = snapshot
        .plan(
            &PublicModelId::new("gpt-5.5").unwrap(),
            &super::operation(),
            snapshot.all_account_scope(),
            &Default::default(),
        )
        .unwrap();
    assert_eq!(plan.candidates().len(), 1);
    assert_eq!(plan.candidates()[0].provider().as_str(), "openai");
}

#[test]
fn known_empty_catalog_should_report_model_not_found() {
    let compiler = RuntimeSnapshotCompiler::new(
        Arc::new(TestSnapshotStore::new(Ok(facts(3, 3)))),
        Arc::new(TestCatalog::Empty),
    );
    let snapshot = block_on(compiler.compile()).expect("compile empty catalog");
    let error = snapshot
        .plan(
            &PublicModelId::new("public-model").expect("model"),
            &super::operation(),
            snapshot.all_account_scope(),
            &gateway_core::routing::RoutingContext {
                required_provider: Some(ProviderKind::new("alpha").expect("provider")),
                ..gateway_core::routing::RoutingContext::default()
            },
        )
        .expect_err("a successfully published empty catalog proves model absence");

    assert_eq!(
        error,
        gateway_core::error::RoutingError::ModelNotFound {
            model: "public-model".to_owned(),
            mapped_model: "upstream-model".to_owned(),
        },
    );
}

#[test]
fn compiler_retries_when_provider_publishes_catalog_during_compilation() {
    let catalog = Arc::new(PublishingCatalog::default());
    let compiler = RuntimeSnapshotCompiler::new(
        Arc::new(TestSnapshotStore::new(Ok(facts(3, 3)))),
        catalog.clone(),
    );

    let snapshot = block_on(compiler.compile()).expect("stable catalog snapshot");

    assert_eq!(*catalog.bindings.lock().unwrap(), [None]);
    assert_eq!(catalog.queries.load(Ordering::SeqCst), 2);
    assert_eq!(
        snapshot
            .provider_catalog_generations()
            .get(&ProviderKind::new("alpha").expect("provider"))
            .map(|generation| generation.get()),
        Some(1),
    );
    let profiles =
        snapshot.public_model_profiles_for_provider(&ProviderKind::new("alpha").expect("provider"));
    assert_eq!(
        profiles
            .iter()
            .map(|profile| profile.model().as_str())
            .collect::<Vec<_>>(),
        vec!["public-model", "upstream-model"],
    );
}

#[test]
fn catalog_stability_retry_reuses_and_retains_extensions_for_the_same_revision() {
    let catalog = Arc::new(PublishingCatalog::default());
    let drops = Arc::new(AtomicUsize::new(0));
    let extensions = Arc::new(CountingExtensionPreparation {
        prepares: AtomicUsize::new(0),
        drops: Arc::clone(&drops),
    });
    let compiler = RuntimeSnapshotCompiler::new(
        Arc::new(TestSnapshotStore::new(Ok(facts(3, 3)))),
        catalog.clone(),
    )
    .with_extensions(extensions.clone());

    let snapshot = block_on(compiler.compile()).expect("stable catalog snapshot");

    assert_eq!(
        *catalog.bindings.lock().unwrap(),
        [Some(snapshot.extensions().unwrap().id().clone())]
    );
    assert_eq!(catalog.queries.load(Ordering::SeqCst), 2);
    assert_eq!(
        extensions.prepares.load(Ordering::SeqCst),
        1,
        "catalog generation retry must not prepare a second extension set"
    );
    assert_eq!(snapshot.extensions().unwrap().id().as_str(), "prepared-1");
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(snapshot);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn catalog_stability_retry_reprepares_extensions_after_revision_change() {
    let catalog = Arc::new(PublishingCatalog::default());
    let drops = Arc::new(AtomicUsize::new(0));
    let extensions = Arc::new(CountingExtensionPreparation {
        prepares: AtomicUsize::new(0),
        drops: Arc::clone(&drops),
    });
    let compiler = RuntimeSnapshotCompiler::new(
        Arc::new(SequencedSnapshotStore {
            facts: vec![facts(1, 1), facts(2, 2)],
            loads: AtomicUsize::new(0),
            current_revision: revision(2),
        }),
        catalog.clone(),
    )
    .with_extensions(extensions.clone());

    let snapshot = block_on(compiler.compile()).expect("new revision snapshot");

    assert_eq!(
        *catalog.bindings.lock().unwrap(),
        [Some(snapshot.extensions().unwrap().id().clone())]
    );
    assert_eq!(snapshot.revision(), revision(2));
    assert_eq!(snapshot.extensions().unwrap().id().as_str(), "prepared-2");
    assert_eq!(extensions.prepares.load(Ordering::SeqCst), 2);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    drop(snapshot);
    assert_eq!(drops.load(Ordering::SeqCst), 2);
}

#[test]
fn compiler_should_freeze_valid_client_min_versions() {
    let store = Arc::new(TestSnapshotStore::new(Ok(facts_with_min_versions(
        1,
        1,
        Some("26.825.6671".to_owned()),
        Some("0.40.0".to_owned()),
    ))));

    let snapshot = block_on(compiler(store).compile()).expect("valid min versions");

    assert_eq!(
        snapshot
            .min_codex_client_versions()
            .desktop()
            .map(ToString::to_string)
            .as_deref(),
        Some("26.825.6671")
    );
    assert_eq!(
        snapshot
            .min_codex_client_versions()
            .cli()
            .map(ToString::to_string)
            .as_deref(),
        Some("0.40.0")
    );
}

#[test]
fn compiler_should_reject_invalid_persisted_client_min_version() {
    let store = Arc::new(TestSnapshotStore::new(Ok(facts_with_min_versions(
        1,
        1,
        None,
        Some("v0.40.0".to_owned()),
    ))));

    assert_eq!(
        block_on(compiler(store).compile()).expect_err("invalid min version"),
        RuntimeSnapshotCompileError::InvalidData
    );
}

fn facts(config_revision: u64, observed_current_revision: u64) -> SnapshotFacts {
    facts_with_min_versions(config_revision, observed_current_revision, None, None)
}

#[test]
fn peer_policy_compilation_keeps_all_accounts_in_explicit_enabled_groups() {
    use gateway_core::{
        account::ProviderAccountId, policy::ClientPeerSharing, routing::AccountGroupId,
    };
    struct DirectCatalog;
    impl ProviderCatalogPort for DirectCatalog {
        fn is_direct_account(&self, provider: &ProviderKind, kind: &str) -> bool {
            provider.as_str() == "alpha" && kind == "oauth"
        }
        fn catalog_generations(&self) -> BTreeMap<ProviderKind, ProviderCatalogGeneration> {
            BTreeMap::from([(
                ProviderKind::new("alpha").unwrap(),
                ProviderCatalogGeneration::new(1),
            )])
        }
        fn query_model_capabilities(
            &self,
            _: &ProviderKind,
        ) -> BoxFuture<'_, Result<Vec<ProviderModelCapabilities>, ProviderCatalogUnavailable>>
        {
            Box::pin(async { Ok(Vec::new()) })
        }
    }
    let group = AccountGroupId::new("grp_11111111111111111111111111111111").unwrap();
    let direct = ProviderAccountId::new("acct_direct").unwrap();
    let proxy = ProviderAccountId::new("acct_proxy").unwrap();
    for (bound, enabled, expected) in [
        (true, true, true),
        (true, false, false),
        (false, true, false),
    ] {
        let facts = SnapshotFacts::new(
            revision(1),
            revision(1),
            SettingsValues::new(3, "smart", BTreeMap::new(), None, None),
            vec![
                SnapshotClientPolicyFacts::new(
                    ClientApiKeyId::new("key_peer").unwrap(),
                    PlaintextClientApiKey::new("sk_peer_test").unwrap(),
                    if bound {
                        vec![group.clone()]
                    } else {
                        Vec::new()
                    },
                    RateLimits::unlimited(),
                )
                .with_peer_sharing(ClientPeerSharing {
                    enabled: true,
                    ..Default::default()
                }),
            ],
            vec![SnapshotAccountGroupFacts::new(
                group.clone(),
                "共享组".into(),
                enabled,
            )],
            vec![
                SnapshotProviderAccountFacts::new(direct.clone(), "alpha")
                    .with_authentication_kind("oauth".into()),
                SnapshotProviderAccountFacts::new(proxy.clone(), "alpha")
                    .with_authentication_kind("api_key".into()),
            ],
            vec![
                SnapshotAccountGroupMemberFacts::new(group.clone(), direct.clone()),
                SnapshotAccountGroupMemberFacts::new(group.clone(), proxy.clone()),
            ],
        );
        let snapshot = block_on(
            RuntimeSnapshotCompiler::new(
                Arc::new(TestSnapshotStore::new(Ok(facts))),
                Arc::new(DirectCatalog),
            )
            .compile(),
        )
        .unwrap();
        let scope = snapshot.client_policies().next().unwrap().account_scope();
        assert_eq!(scope.allows(&direct), expected);
        assert_eq!(scope.allows(&proxy), expected);
        assert_eq!(scope.provider_kinds().is_empty(), !expected);
    }
}

fn facts_with_min_versions(
    config_revision: u64,
    observed_current_revision: u64,
    desktop: Option<String>,
    cli: Option<String>,
) -> SnapshotFacts {
    SnapshotFacts::new(
        revision(config_revision),
        revision(observed_current_revision),
        SettingsValues::new(
            3,
            "smart",
            BTreeMap::from([("public-model".to_owned(), "upstream-model".to_owned())]),
            desktop,
            cli,
        ),
        vec![SnapshotClientPolicyFacts::new(
            ClientApiKeyId::new("key_one").expect("key ID"),
            PlaintextClientApiKey::new("sk_test").expect("plaintext key"),
            Vec::new(),
            RateLimits::unlimited(),
        )],
        Vec::<SnapshotAccountGroupFacts>::new(),
        Vec::<SnapshotProviderAccountFacts>::new(),
        Vec::<SnapshotAccountGroupMemberFacts>::new(),
    )
}

fn facts_revision(facts: &SnapshotFacts) -> ConfigRevision {
    facts.config_revision()
}

fn compiler(store: Arc<dyn SnapshotStorePort>) -> RuntimeSnapshotCompiler {
    RuntimeSnapshotCompiler::new(store, Arc::new(TestCatalog::NoProviders))
}

fn revision(value: u64) -> ConfigRevision {
    ConfigRevision::new(value).expect("positive revision")
}

#[test]
fn global_request_location_should_be_frozen_when_snapshot_is_published() {
    use gateway_core::account::{ProviderAccountId, RequestLocation};
    use gateway_core::runtime::RuntimeSnapshotHandle;
    use gateway_core::settings::OpenAiRequestCountry;
    let make_snapshot = |version, timezone: &str, enabled, country| {
        let location = RequestLocation {
            timezone: timezone.parse().unwrap(),
            ..RequestLocation::default()
        };
        let facts = SnapshotFacts::new(
            revision(version),
            revision(version),
            SettingsValues::new(3, "smart", BTreeMap::new(), None, None)
                .with_request_location(location, enabled)
                .with_openai_websocket_pool(gateway_core::settings::OpenAiWebSocketPoolSettings {
                    fast_path_budget_ms: version * 100,
                    ..Default::default()
                })
                .with_openai_request_settings(gateway_core::settings::OpenAiRequestSettings {
                    request_country: country,
                    residency: (version == 1).then(|| "us".to_owned()),
                    account_routing_override: (version == 1).then(|| "us_cr".to_owned()),
                    ..Default::default()
                }),
            Vec::new(),
            Vec::new(),
            vec![SnapshotProviderAccountFacts::new(
                ProviderAccountId::new("acct_location").unwrap(),
                "alpha",
            )],
            Vec::new(),
        );
        block_on(
            RuntimeSnapshotCompiler::new(
                Arc::new(TestSnapshotStore::new(Ok(facts))),
                Arc::new(TestCatalog::Unavailable),
            )
            .compile(),
        )
        .unwrap()
    };
    let handle = RuntimeSnapshotHandle::new(make_snapshot(
        1,
        "Asia/Tokyo",
        true,
        OpenAiRequestCountry::Passthrough {},
    ));
    let frozen = handle.acquire().unwrap();
    let plan = |snapshot: &gateway_core::routing::RuntimeSnapshot| {
        snapshot
            .plan(
                &PublicModelId::new("public-model").unwrap(),
                &super::operation(),
                snapshot.all_account_scope(),
                &gateway_core::routing::RoutingContext::default(),
            )
            .unwrap()
    };
    let old_plan = plan(&frozen);
    handle.publish(make_snapshot(
        2,
        "America/New_York",
        true,
        OpenAiRequestCountry::FollowLocation {},
    ));
    assert_eq!(old_plan.openai_websocket_pool().fast_path_budget_ms, 100);
    assert_eq!(
        plan(&handle.acquire().unwrap())
            .openai_websocket_pool()
            .fast_path_budget_ms,
        200
    );
    assert_eq!(
        old_plan.openai_request_settings().residency.as_deref(),
        Some("us")
    );
    assert_eq!(
        old_plan
            .openai_request_settings()
            .account_routing_override
            .as_deref(),
        Some("us_cr")
    );
    assert_eq!(
        plan(&handle.acquire().unwrap()).openai_request_settings(),
        &gateway_core::settings::OpenAiRequestSettings {
            request_country: OpenAiRequestCountry::FollowLocation {},
            ..Default::default()
        }
    );
    assert_eq!(
        old_plan.openai_request_settings().request_country,
        OpenAiRequestCountry::Passthrough {}
    );
    assert_eq!(
        plan(&handle.acquire().unwrap())
            .openai_request_settings()
            .request_country,
        OpenAiRequestCountry::FollowLocation {}
    );
    assert_eq!(
        old_plan.request_location().unwrap().timezone.name(),
        "Asia/Tokyo"
    );
    assert_eq!(
        plan(&frozen).request_location().unwrap().timezone.name(),
        "Asia/Tokyo"
    );
    assert_eq!(
        plan(&handle.acquire().unwrap())
            .request_location()
            .unwrap()
            .timezone
            .name(),
        "America/New_York"
    );
    handle.publish(make_snapshot(3, "Asia/Tokyo", false, Default::default()));
    assert!(
        plan(&handle.acquire().unwrap())
            .request_location()
            .is_none()
    );
    assert_eq!(
        old_plan.request_location().unwrap().timezone.name(),
        "Asia/Tokyo"
    );
    handle.publish(make_snapshot(4, "Asia/Tokyo", true, Default::default()));
    assert_eq!(
        plan(&handle.acquire().unwrap())
            .request_location()
            .unwrap()
            .timezone
            .name(),
        "Asia/Tokyo"
    );
}

#[test]
fn decompression_setting_should_validate_and_remain_frozen_across_publication() {
    use gateway_core::runtime::RuntimeSnapshotHandle;
    let compile = |version, bytes| {
        let facts = SnapshotFacts::new(
            revision(version),
            revision(version),
            SettingsValues::new(3, "smart", BTreeMap::new(), None, None)
                .with_responses_max_decompressed_body_bytes(bytes),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        block_on(compiler(Arc::new(TestSnapshotStore::new(Ok(facts)))).compile())
    };
    for invalid in [0, u64::MAX] {
        assert!(matches!(
            compile(1, invalid),
            Err(RuntimeSnapshotCompileError::InvalidData)
        ));
    }
    let handle = RuntimeSnapshotHandle::new(compile(1, 64 * 1024 * 1024).unwrap());
    let reader = handle.downgrade();
    let frozen = reader.acquire().unwrap();
    handle.publish(compile(2, 128 * 1024 * 1024).unwrap());
    assert_eq!(
        handle
            .acquire()
            .unwrap()
            .responses_max_decompressed_body_bytes(),
        128 * 1024 * 1024
    );
    assert_eq!(
        frozen.responses_max_decompressed_body_bytes(),
        64 * 1024 * 1024
    );
    assert_eq!(
        reader
            .acquire()
            .unwrap()
            .responses_max_decompressed_body_bytes(),
        128 * 1024 * 1024
    );
    handle.publish(compile(3, 1024 * 1024).unwrap());
    assert_eq!(
        handle
            .acquire()
            .unwrap()
            .responses_max_decompressed_body_bytes(),
        1024 * 1024
    );
    handle.suspend();
    assert!(reader.acquire().is_err());
    drop(handle);
    assert!(reader.acquire().is_err());
}

#[test]
fn fast_mode_merges_only_enabled_bound_groups_of_the_selected_account() {
    use gateway_core::account::ProviderAccountId;
    use gateway_core::routing::AccountGroupId;
    for (mode, other_mode, expected) in [
        (FastMode::Default, FastMode::Default, FastMode::Default),
        (FastMode::Default, FastMode::Enabled, FastMode::Enabled),
        (FastMode::Default, FastMode::Disabled, FastMode::Disabled),
        (FastMode::Enabled, FastMode::Default, FastMode::Enabled),
        (FastMode::Enabled, FastMode::Enabled, FastMode::Enabled),
        (FastMode::Enabled, FastMode::Disabled, FastMode::Disabled),
        (FastMode::Disabled, FastMode::Default, FastMode::Disabled),
        (FastMode::Disabled, FastMode::Enabled, FastMode::Disabled),
        (FastMode::Disabled, FastMode::Disabled, FastMode::Disabled),
        (FastMode::Default, FastMode::Ultrafast, FastMode::Ultrafast),
        (FastMode::Ultrafast, FastMode::Default, FastMode::Ultrafast),
        (
            FastMode::Ultrafast,
            FastMode::Ultrafast,
            FastMode::Ultrafast,
        ),
        (FastMode::Enabled, FastMode::Ultrafast, FastMode::Enabled),
        (FastMode::Ultrafast, FastMode::Enabled, FastMode::Enabled),
        (FastMode::Disabled, FastMode::Ultrafast, FastMode::Disabled),
        (FastMode::Ultrafast, FastMode::Disabled, FastMode::Disabled),
    ] {
        for group_enabled in [false, true] {
            for bound in [false, true] {
                let group_id = AccountGroupId::new("grp_00000000000000000000000000000001").unwrap();
                let open_group_id =
                    AccountGroupId::new("grp_00000000000000000000000000000002").unwrap();
                let account_id = ProviderAccountId::new("acct_fast_policy").unwrap();
                let first_account = ProviderAccountId::new("acct_first_group").unwrap();
                let second_account = ProviderAccountId::new("acct_second_group").unwrap();
                let facts = SnapshotFacts::new(
                    revision(1),
                    revision(1),
                    SettingsValues::new(3, "smart", BTreeMap::new(), None, None),
                    vec![SnapshotClientPolicyFacts::new(
                        ClientApiKeyId::new("key_fast_policy").unwrap(),
                        PlaintextClientApiKey::new("sk_fast_policy").unwrap(),
                        if bound {
                            vec![group_id.clone(), open_group_id.clone()]
                        } else {
                            Vec::new()
                        },
                        RateLimits::unlimited(),
                    )],
                    vec![
                        SnapshotAccountGroupFacts::new(
                            group_id.clone(),
                            "Restricted".to_owned(),
                            group_enabled,
                        )
                        .with_fast_mode(mode),
                        SnapshotAccountGroupFacts::new(
                            open_group_id.clone(),
                            "Open".to_owned(),
                            true,
                        )
                        .with_fast_mode(other_mode),
                    ],
                    [&account_id, &first_account, &second_account]
                        .into_iter()
                        .map(|id| SnapshotProviderAccountFacts::new(id.clone(), "alpha"))
                        .collect(),
                    vec![
                        SnapshotAccountGroupMemberFacts::new(
                            group_id.clone(),
                            first_account.clone(),
                        ),
                        SnapshotAccountGroupMemberFacts::new(
                            open_group_id.clone(),
                            second_account.clone(),
                        ),
                        SnapshotAccountGroupMemberFacts::new(group_id, account_id.clone()),
                        SnapshotAccountGroupMemberFacts::new(open_group_id, account_id.clone()),
                    ],
                );
                let snapshot = block_on(
                    RuntimeSnapshotCompiler::new(
                        Arc::new(TestSnapshotStore::new(Ok(facts))),
                        Arc::new(TestCatalog::Unavailable),
                    )
                    .compile(),
                )
                .unwrap();
                let scope = snapshot
                    .client_policies()
                    .next()
                    .unwrap()
                    .account_scope()
                    .clone();
                assert!(scope.allows(&account_id));
                let plan = snapshot
                    .plan(
                        &PublicModelId::new("public-model").unwrap(),
                        &super::operation(),
                        scope,
                        &Default::default(),
                    )
                    .unwrap();
                for (account, effective) in [
                    (
                        &account_id,
                        if group_enabled { expected } else { other_mode },
                    ),
                    (
                        &first_account,
                        if group_enabled {
                            mode
                        } else {
                            FastMode::Default
                        },
                    ),
                    (&second_account, other_mode),
                ] {
                    assert_eq!(
                        plan.account_scope()
                            .fast_mode_for_account(account, "public-model"),
                        if bound { effective } else { FastMode::Default },
                        "account={account}, mode={mode:?}, other={other_mode:?}, enabled={group_enabled}, bound={bound}"
                    );
                }
                assert_eq!(
                    plan.account_scope().allows(&first_account),
                    !bound || group_enabled
                );
            }
        }
    }
}

#[test]
fn fast_mode_ignores_unbound_groups_and_groups_that_deny_the_model() {
    use gateway_core::account::{AccountModelAccess, AccountModelAccessMode, ProviderAccountId};
    use gateway_core::routing::AccountGroupId;

    let group = |id| AccountGroupId::new(format!("grp_{id:032x}")).unwrap();
    let account = ProviderAccountId::new("acct_model_fast").unwrap();
    let facts = SnapshotFacts::new(
        revision(1),
        revision(1),
        SettingsValues::new(3, "smart", BTreeMap::new(), None, None),
        vec![SnapshotClientPolicyFacts::new(
            ClientApiKeyId::new("key_model_fast").unwrap(),
            PlaintextClientApiKey::new("fixture-model-fast").unwrap(),
            vec![group(1), group(2)],
            RateLimits::unlimited(),
        )],
        vec![
            SnapshotAccountGroupFacts::new(group(1), "Fast".into(), true)
                .with_fast_mode(FastMode::Enabled)
                .with_model_access(
                    AccountModelAccess::new(
                        AccountModelAccessMode::Allowlist,
                        vec!["fast-model".into()],
                    )
                    .unwrap(),
                ),
            SnapshotAccountGroupFacts::new(group(2), "Standard".into(), true)
                .with_fast_mode(FastMode::Disabled)
                .with_model_access(
                    AccountModelAccess::new(
                        AccountModelAccessMode::Denylist,
                        vec!["fast-model".into()],
                    )
                    .unwrap(),
                ),
            SnapshotAccountGroupFacts::new(group(3), "Unbound".into(), true)
                .with_fast_mode(FastMode::Disabled),
        ],
        vec![SnapshotProviderAccountFacts::new(account.clone(), "alpha")],
        (1..=3)
            .map(|id| SnapshotAccountGroupMemberFacts::new(group(id), account.clone()))
            .collect(),
    );
    let snapshot = block_on(
        RuntimeSnapshotCompiler::new(
            Arc::new(TestSnapshotStore::new(Ok(facts))),
            Arc::new(TestCatalog::Unavailable),
        )
        .compile(),
    )
    .unwrap();
    let scope = snapshot.client_policies().next().unwrap().account_scope();
    for (model, expected) in [
        ("fast-model", FastMode::Enabled),
        ("standard-model", FastMode::Disabled),
    ] {
        assert!(scope.allows_model(&account, model));
        assert_eq!(scope.fast_mode_for_account(&account, model), expected);
    }
}

#[test]
fn group_features_use_enabled_groups_and_require_a_common_grant() {
    use gateway_core::account::{GroupFeature, GroupPermissions, ProviderAccountId};
    use gateway_core::routing::AccountGroupId;
    let permissions = |allowed: bool| GroupPermissions {
        image_generation: allowed,
        subagents: !allowed,
        sound: allowed,
        video_understanding: !allowed,
        live: allowed,
        transcription: !allowed,
    };
    for (allowed, other_allowed) in [(true, true), (true, false), (false, true), (false, false)] {
        for group_enabled in [false, true] {
            for bound in [false, true] {
                let group_id = AccountGroupId::new("grp_00000000000000000000000000000001").unwrap();
                let open_group_id =
                    AccountGroupId::new("grp_00000000000000000000000000000002").unwrap();
                let account_id = ProviderAccountId::new("acct_fast_policy").unwrap();
                let facts = SnapshotFacts::new(
                    revision(1),
                    revision(1),
                    SettingsValues::new(3, "smart", BTreeMap::new(), None, None),
                    vec![SnapshotClientPolicyFacts::new(
                        ClientApiKeyId::new("key_fast_policy").unwrap(),
                        PlaintextClientApiKey::new("sk_fast_policy").unwrap(),
                        if bound {
                            vec![group_id.clone(), open_group_id.clone()]
                        } else {
                            Vec::new()
                        },
                        RateLimits::unlimited(),
                    )],
                    vec![
                        SnapshotAccountGroupFacts::new(
                            group_id.clone(),
                            "Restricted".to_owned(),
                            group_enabled,
                        )
                        .with_permissions(permissions(allowed)),
                        SnapshotAccountGroupFacts::new(
                            open_group_id.clone(),
                            "Open".to_owned(),
                            true,
                        )
                        .with_permissions(permissions(other_allowed)),
                    ],
                    vec![SnapshotProviderAccountFacts::new(
                        account_id.clone(),
                        "alpha",
                    )],
                    vec![
                        SnapshotAccountGroupMemberFacts::new(group_id, account_id.clone()),
                        SnapshotAccountGroupMemberFacts::new(open_group_id, account_id.clone()),
                    ],
                );
                let snapshot = block_on(
                    RuntimeSnapshotCompiler::new(
                        Arc::new(TestSnapshotStore::new(Ok(facts))),
                        Arc::new(TestCatalog::Unavailable),
                    )
                    .compile(),
                )
                .unwrap();
                let scope = snapshot
                    .client_policies()
                    .next()
                    .unwrap()
                    .account_scope()
                    .clone();
                assert!(scope.allows(&account_id));
                let any_image = !bound || (group_enabled && allowed) || other_allowed;
                let any_video = !bound || (group_enabled && !allowed) || !other_allowed;
                assert_eq!(
                    scope.permissions(),
                    GroupPermissions {
                        image_generation: any_image,
                        subagents: any_video,
                        sound: any_image,
                        video_understanding: any_video,
                        live: any_image,
                        transcription: any_video,
                    },
                    "allowed={allowed}, other={other_allowed}, enabled={group_enabled}, bound={bound}"
                );
                assert_eq!(
                    scope.for_feature(GroupFeature::Transcription).is_ok(),
                    any_video
                );
                let images = scope.for_feature(GroupFeature::ImageGeneration);
                assert_eq!(images.is_ok(), any_image);
                if let Ok(images) = images {
                    assert!(images.allows(&account_id));
                    // 即使账号同时在两个组，也不能拼接来自不同组的生图和子代理授权
                    assert_eq!(
                        images
                            .for_feature(GroupFeature::CollaborativeSubagents)
                            .is_ok(),
                        !bound
                    );
                }
            }
        }
    }
}

#[test]
fn key_profiles_replace_whole_global_choice_and_previous_snapshot_stays_frozen() {
    use gateway_core::account::OpaqueProviderData;
    let provider = ProviderKind::new("alpha").unwrap();
    let document = |label| {
        OpaqueProviderData::new(
            serde_json::json!({"choice":label})
                .as_object()
                .unwrap()
                .clone(),
        )
    };
    let build = |global, overridden| {
        let profiles = BTreeMap::from([(provider.clone(), document(global))]);
        let settings = SettingsValues::new(3, "smart", BTreeMap::new(), None, None)
            .with_request_profiles(profiles);
        let inherited = SnapshotClientPolicyFacts::new(
            ClientApiKeyId::new("key_inherited").unwrap(),
            PlaintextClientApiKey::new("sk_inherited").unwrap(),
            vec![],
            RateLimits::unlimited(),
        );
        let independent = SnapshotClientPolicyFacts::new(
            ClientApiKeyId::new("key_independent").unwrap(),
            PlaintextClientApiKey::new("sk_independent").unwrap(),
            vec![],
            RateLimits::unlimited(),
        )
        .with_request_profiles(if overridden {
            BTreeMap::from([(provider.clone(), document("override"))])
        } else {
            BTreeMap::new()
        });
        block_on(
            compiler(Arc::new(TestSnapshotStore::new(Ok(SnapshotFacts::new(
                revision(1),
                revision(1),
                settings,
                vec![inherited, independent],
                vec![],
                vec![],
                vec![],
            )))))
            .compile(),
        )
        .unwrap()
    };
    let values = |snapshot: &gateway_core::routing::RuntimeSnapshot| {
        let settings = gateway_core::routing::request_settings::RequestSettings::new(Arc::new(
            snapshot.clone(),
        ));
        let mut values: Vec<_> = snapshot
            .client_policies()
            .map(|policy| {
                if policy.key_id().as_str() == "key_inherited" {
                    assert!(policy.defaults().request_profiles.is_empty());
                }
                settings
                    .apply_policy(policy.clone())
                    .account_scope()
                    .request_profile(&provider)
                    .unwrap()
                    .expose_to_provider()["choice"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        values.sort();
        values
    };
    let previous = build("global-a", true);
    assert_eq!(values(&build("global-b", true)), ["global-b", "override"]);
    assert_eq!(values(&previous), ["global-a", "override"]);
    assert_eq!(values(&build("global-b", false)), ["global-b", "global-b"]);
}

#[test]
fn direct_reviewer_model_freezes_only_authorized_native_catalog_accounts() {
    use gateway_core::account::{AccountModelAccess, AccountModelAccessMode, ProviderAccountId};
    const TARGET: &str = "codex-auto-review";
    const LUNA: &str = "gpt-5.6-luna";
    struct Catalog;
    impl ProviderCatalogPort for Catalog {
        fn is_direct_account(&self, _: &ProviderKind, kind: &str) -> bool {
            kind == "oauth"
        }
        fn catalog_generations(&self) -> BTreeMap<ProviderKind, ProviderCatalogGeneration> {
            [(
                ProviderKind::new("openai").unwrap(),
                ProviderCatalogGeneration::new(1),
            )]
            .into()
        }
        fn query_model_capabilities(
            &self,
            _: &ProviderKind,
        ) -> BoxFuture<'_, Result<Vec<ProviderModelCapabilities>, ProviderCatalogUnavailable>>
        {
            Box::pin(async {
                Ok(vec![
                    ProviderModelCapabilities::new(
                        UpstreamModelId::new(TARGET).unwrap(),
                        super::capabilities(),
                    )
                    .with_catalog_accounts(
                        [
                            "acct_oauth",
                            "acct_oauth_backup",
                            "acct_denied",
                            "acct_blocked",
                            "acct_key",
                        ]
                        .map(|id| ProviderAccountId::new(id).unwrap())
                        .into(),
                    ),
                    ProviderModelCapabilities::new(
                        UpstreamModelId::new(LUNA).unwrap(),
                        super::capabilities(),
                    ),
                ])
            })
        }
    }
    let facts = SnapshotFacts::new(
        revision(1),
        revision(1),
        super::settings(),
        vec![],
        vec![],
        [
            "acct_oauth",
            "acct_oauth_backup",
            "acct_denied",
            "acct_blocked",
            "acct_unpublished",
            "acct_key",
        ]
        .map(|id| {
            let account =
                SnapshotProviderAccountFacts::new(ProviderAccountId::new(id).unwrap(), "openai")
                    .with_authentication_kind(
                        if id == "acct_key" { "api_key" } else { "oauth" }.into(),
                    );
            if matches!(id, "acct_denied" | "acct_blocked") {
                let allowed = if id == "acct_denied" {
                    LUNA
                } else {
                    "unrelated-model"
                };
                account.with_model_access(
                    AccountModelAccess::new(
                        AccountModelAccessMode::Allowlist,
                        vec![allowed.into()],
                    )
                    .unwrap(),
                )
            } else {
                account
            }
        })
        .into(),
        vec![],
    );
    let snapshot = block_on(
        RuntimeSnapshotCompiler::new(
            Arc::new(TestSnapshotStore::new(Ok(facts))),
            Arc::new(Catalog),
        )
        .compile(),
    )
    .unwrap();
    let snapshot = snapshot.with_extensions(Some(ExtensionSetReference::new(
        ExtensionSetId::new("review-catalog".into()).unwrap(),
        Arc::new(ModelLease(vec![gateway_core::routing::ContributedModel {
            owner: "review-plugin".into(),
            protocol: "openai".into(),
            id: PublicModelId::new(TARGET).unwrap(),
            provider: ProviderKind::new("openai").unwrap(),
            accounts: Arc::new(
                ["acct_oauth", "acct_unpublished"]
                    .map(|id| ProviderAccountId::new(id).unwrap())
                    .into(),
            ),
            capabilities: super::capabilities(),
            presentation: ModelPresentation::new(Some("Review".into()), None),
        }])),
    )));
    let plan = |fixed: Option<&str>, owner: Option<&str>, adapter_account: Option<&str>| {
        let scope = snapshot.all_account_scope();
        let provider = ProviderKind::new("openai").unwrap();
        let target = UpstreamModelId::new(TARGET).unwrap();
        let fixed = fixed.map(|id| ProviderAccountId::new(id).unwrap());
        let owner = owner.map(|id| ProviderAccountId::new(id).unwrap());
        let scope = match fixed {
            Some(id) => Arc::new(scope.restricted_to(&Default::default(), &[id].into())),
            None => scope,
        };
        snapshot.plan_with_direct_account_model(
            &PublicModelId::new(LUNA).unwrap(),
            &super::operation(),
            scope,
            &Default::default(),
            gateway_core::routing::DirectAccountModel {
                provider: &provider,
                model: &target,
                continuation_owner: owner.as_ref(),
            },
            |id| Some(id.as_str()) != adapter_account,
        )
    };
    let oauth_accounts = &["acct_oauth", "acct_oauth_backup"][..];
    for (fixed, owner, expected_model, expected_accounts) in [
        (None, None, TARGET, oauth_accounts),
        (None, Some("acct_oauth"), TARGET, oauth_accounts),
        (Some("acct_oauth"), None, TARGET, &["acct_oauth"][..]),
        (Some("acct_key"), None, LUNA, &["acct_key"][..]),
        (
            None,
            Some("acct_key"),
            LUNA,
            &[
                "acct_oauth",
                "acct_oauth_backup",
                "acct_denied",
                "acct_unpublished",
                "acct_key",
            ][..],
        ),
    ] {
        let frozen = plan(fixed, owner, None).unwrap();
        assert_eq!(
            frozen.candidates().len(),
            1,
            "retry must retain the selected model"
        );
        let candidate = &frozen.candidates()[0];
        assert_eq!(
            candidate.requires_direct_authentication(),
            expected_model == TARGET
        );
        assert_eq!(candidate.upstream_model().unwrap().as_str(), expected_model);
        for id in [
            "acct_key",
            "acct_oauth",
            "acct_oauth_backup",
            "acct_denied",
            "acct_unpublished",
            "acct_blocked",
        ] {
            assert_eq!(
                candidate
                    .account_scope()
                    .allows_model(&ProviderAccountId::new(id).unwrap(), expected_model),
                expected_accounts.contains(&id)
            );
        }
    }
    for id in ["acct_denied", "acct_unpublished"] {
        let preserved = plan(Some(id), None, None).unwrap();
        let candidate = &preserved.candidates()[0];
        assert_eq!(candidate.upstream_model().unwrap().as_str(), LUNA);
        assert!(
            candidate
                .account_scope()
                .allows_model(&ProviderAccountId::new(id).unwrap(), LUNA)
        );
    }
    assert!(plan(Some("acct_blocked"), None, None).is_err());
    let adapter_plan = plan(None, Some("acct_oauth"), Some("acct_oauth")).unwrap();
    assert_eq!(
        adapter_plan.candidates()[0]
            .upstream_model()
            .unwrap()
            .as_str(),
        LUNA
    );
    let settings = snapshot
        .settings()
        .clone()
        .with_model_mappings([(LUNA.into(), "custom".into())].into());
    let configured = snapshot.with_settings(&settings).unwrap();
    let configured_plan = configured.plan_with_direct_account_model(
        &PublicModelId::new(LUNA).unwrap(),
        &super::operation(),
        configured.all_account_scope(),
        &Default::default(),
        gateway_core::routing::DirectAccountModel {
            provider: &ProviderKind::new("openai").unwrap(),
            model: &UpstreamModelId::new(TARGET).unwrap(),
            continuation_owner: None,
        },
        |_| true,
    );
    assert!(
        configured_plan.is_err(),
        "an explicit mapping to an unavailable model must not be bypassed"
    );
}
