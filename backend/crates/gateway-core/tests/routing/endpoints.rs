//! 端点模板冲突、代次冻结、模型与账号授权、原始 HTTP 正文

use super::*;
use gateway_core::{
    routing::{
        ContributedModel, ContributedProvider, EndpointAccount, EndpointMatch, EndpointRegistry,
        ProviderEndpoint, ProviderOrigin, RoutingPlan,
        extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference},
    },
    validation::{OperationError, RoutingError},
};

struct Published {
    endpoints: EndpointRegistry,
    providers: Vec<ContributedProvider>,
    models: Vec<ContributedModel>,
}

impl ExtensionSetLease for Published {
    fn is_ready(&self) -> bool {
        true
    }

    fn endpoints(&self) -> Option<&EndpointRegistry> {
        Some(&self.endpoints)
    }

    fn providers(&self) -> &[ContributedProvider] {
        &self.providers
    }

    fn models(&self) -> &[ContributedModel] {
        &self.models
    }
}

fn provider(name: &str) -> ProviderKind {
    ProviderKind::new(format!("p-team-{name}")).unwrap()
}

fn endpoint(path: &str, model: Option<&str>, account: EndpointAccount) -> ProviderEndpoint {
    ProviderEndpoint {
        method: "PATCH".into(),
        path: path.into(),
        operation: "render:submit".into(),
        model: model.map(str::to_owned),
        account,
        websocket: false,
    }
}

fn published(id: &str, operation: &str) -> RuntimeSnapshot {
    let base = super::snapshot::platform_snapshot();
    let set = base.extensions().unwrap();
    let shared = endpoint("/render", Some("$model"), EndpointAccount::Schedule);
    let fixed = endpoint("/preview", Some("chat"), EndpointAccount::None);
    let task = endpoint(
        "/tasks/{id}",
        None,
        EndpointAccount::Bound {
            parameter: "id".into(),
        },
    );
    let stream = ProviderEndpoint {
        method: "GET".into(),
        websocket: true,
        ..endpoint("/events/{id}", None, EndpointAccount::None)
    };
    let endpoints = EndpointRegistry::new([
        (provider("a"), shared.clone()),
        (provider("b"), shared),
        (provider("a"), fixed),
        (provider("a"), task),
        (provider("a"), stream),
    ])
    .unwrap();
    let mut models = set.models().to_vec();
    for model in &mut models {
        model.capabilities = ModelCapabilities::new(BTreeSet::new(), None)
            .with_endpoint_operations([operation.to_owned()]);
    }
    let providers = set.providers().to_vec();
    base.with_extensions(Some(ExtensionSetReference::new(
        ExtensionSetId::new(id.to_owned()).unwrap(),
        Arc::new(Published {
            endpoints,
            providers,
            models,
        }),
    )))
}

fn scope(view: &RuntimeSnapshot, name: &str) -> Arc<FrozenAccountScope> {
    view.client_policy(&ClientApiKeyId::new(name).unwrap())
        .unwrap()
        .account_scope()
        .clone()
}

fn operation_for(matched: &EndpointMatch) -> Operation {
    Operation::ProviderHttp(
        ProviderHttpRequest::for_endpoint(
            matched.clone(),
            None,
            vec![],
            RawHttpPayload::new("provider-http", Bytes::new()).unwrap(),
        )
        .unwrap(),
    )
}

fn plan(
    view: &RuntimeSnapshot,
    scope: Arc<FrozenAccountScope>,
    matched: &EndpointMatch,
) -> Result<RoutingPlan, RoutingError> {
    view.plan_provider_endpoint(
        &matched.provider,
        matched.upstream_model.as_ref(),
        &operation_for(matched),
        scope,
        &Default::default(),
    )
}

#[test]
fn websocket_registration_requires_get_without_restricting_http_methods() {
    let route = |method: &str, websocket| ProviderEndpoint {
        method: method.to_owned(),
        websocket,
        ..endpoint("/events", None, EndpointAccount::None)
    };
    let registry = EndpointRegistry::new([
        (provider("a"), route("GET", true)),
        (provider("a"), route("POST", false)),
        (provider("a"), route("SUBSCRIBE", false)),
    ])
    .unwrap();
    assert!(registry.contains("GET", "/events", true));
    for method in ["POST", "SUBSCRIBE"] {
        assert!(registry.contains(method, "/events", false));
        assert!(matches!(
            EndpointRegistry::new([(provider("a"), route(method, true))]),
            Err(RoutingError::InvalidIdentifier)
        ));
    }
}

#[test]
fn malformed_and_overlapping_templates_do_not_compete_by_registration_order() {
    let entry = |path| endpoint(path, None, EndpointAccount::None);
    for path in [
        "relative",
        "/tasks/{",
        "/tasks/{}",
        "/{id}/{id}",
        "/tasks?x=1",
        "/tasks/{id}x",
    ] {
        assert!(EndpointRegistry::new([(provider("a"), entry(path))]).is_err());
    }
    let bound = endpoint(
        "/tasks/{id}",
        None,
        EndpointAccount::Bound {
            parameter: "missing".into(),
        },
    );
    assert!(EndpointRegistry::new([(provider("a"), bound)]).is_err());
    for invalid in [
        ProviderEndpoint {
            method: "INVALID METHOD".into(),
            ..entry("/")
        },
        ProviderEndpoint {
            operation: "op\n".into(),
            ..entry("/")
        },
        ProviderEndpoint {
            operation: String::new(),
            ..entry("/")
        },
        ProviderEndpoint {
            operation: " ".into(),
            ..entry("/")
        },
        ProviderEndpoint {
            operation: "a".repeat(129),
            ..entry("/")
        },
    ] {
        assert!(EndpointRegistry::new([(provider("a"), invalid)]).is_err());
    }
    let wildcard = entry("/tasks/{id}");
    let exact = entry("/tasks/current");
    assert!(
        EndpointRegistry::new([
            (provider("a"), wildcard.clone()),
            (provider("a"), exact.clone())
        ])
        .is_err()
    );
    let first = (provider("a"), wildcard);
    let second = (provider("b"), exact);
    for entries in [[first.clone(), second.clone()], [second, first]] {
        let registry = EndpointRegistry::new(entries).unwrap();
        assert!(!registry.contains("PATCH", "/tasks/current", false));
        assert!(registry.contains("PATCH", "/tasks/other", false));
        assert!(!registry.contains("PATCH", "/tasks/", false));
        assert!(!registry.contains("PATCH", "/tasks/other/item", false));
        assert!(!registry.contains("PATCH", "/tasks/other", true));
        assert!(!registry.contains("GET", "/tasks/other", false));
    }
}

#[test]
fn shared_endpoints_route_only_the_declared_operation_to_authorized_model_accounts() {
    let view = published("first", "render:submit");
    assert!(
        view.endpoints()
            .unwrap()
            .requires_model("PATCH", "/render", false)
    );
    let resolve = |model| view.resolve_endpoint("PATCH", "/render", false, model);
    for invalid in [
        None,
        Some("chat-v2"),
        Some("listed-model"),
        Some("p-absent/chat"),
    ] {
        assert!(resolve(invalid).is_err());
    }
    for (name, team) in [
        ("short", "a"),
        ("p-team-a/chat", "a"),
        ("p-team-b/chat", "b"),
    ] {
        let matched = resolve(Some(name)).unwrap();
        assert_eq!(matched.provider, provider(team));
        assert_eq!(matched.upstream_model.as_ref().unwrap().as_str(), "chat-v2");
        assert_eq!(matched.requested_model.as_ref().unwrap().as_str(), name);
        let planned = plan(&view, scope(&view, "key_both"), &matched).unwrap();
        let [candidate] = planned.candidates() else {
            panic!("expected a single endpoint")
        };
        let account = ProviderAccountId::new(format!("acct_{team}")).unwrap();
        assert!(
            candidate
                .account_scope()
                .allowed_account_ids()
                .eq([&account])
        );
        assert_eq!(planned.max_attempts().get(), 1);
        assert_eq!(planned.max_same_account_retries(), 0);
        assert_eq!(
            plan(&view, scope(&view, "key_first"), &matched).is_ok(),
            team == "a"
        );
        assert!(plan(&view, view.all_account_scope(), &matched).is_err());
    }
    let fixed = view
        .resolve_endpoint("PATCH", "/preview", false, None)
        .unwrap();
    assert_eq!(
        fixed.requested_model.as_ref().unwrap().as_str(),
        "p-team-a/chat"
    );
    assert_eq!(
        view.resolve_endpoint("PATCH", "/preview", false, Some("p-team-b/chat"))
            .unwrap(),
        fixed
    );
    assert!(plan(&view, scope(&view, "key_first"), &fixed).is_ok());
    assert!(plan(&view, scope(&view, "key_split"), &fixed).is_err());
    assert!(plan(&view, view.all_account_scope(), &fixed).is_err());
    assert!(
        view.plan(
            fixed.requested_model.as_ref().unwrap(),
            &super::operation(),
            scope(&view, "key_both"),
            &Default::default()
        )
        .is_err()
    );
}

#[test]
fn stale_modified_and_cross_platform_matches_cannot_enter_a_new_plan() {
    let view = published("first", "render:submit");
    let matched = view
        .resolve_endpoint("PATCH", "/render", false, Some("chain"))
        .unwrap();
    let request = operation_for(&matched);
    let accounts = scope(&view, "key_both");
    assert!(
        view.plan(
            &PublicModelId::new("unlisted").unwrap(),
            &request,
            accounts.clone(),
            &Default::default()
        )
        .is_err()
    );
    assert!(
        view.plan_provider_endpoint(
            &provider("b"),
            matched.upstream_model.as_ref(),
            &request,
            accounts.clone(),
            &Default::default()
        )
        .is_err()
    );
    assert!(
        view.plan_provider_endpoint(
            &matched.provider,
            None,
            &request,
            accounts.clone(),
            &Default::default()
        )
        .is_err()
    );
    let next = published("second", "render:submit");
    assert!(plan(&next, scope(&next, "key_both"), &matched).is_err());
    for context in [
        RoutingContext {
            required_provider: Some(provider("b")),
            ..Default::default()
        },
        RoutingContext {
            blocked_providers: [provider("a")].into(),
            ..Default::default()
        },
    ] {
        assert!(
            view.plan_provider_endpoint(
                &matched.provider,
                matched.upstream_model.as_ref(),
                &request,
                accounts.clone(),
                &context,
            )
            .is_err()
        );
    }
    let removed = published("third", "render:inspect");
    assert!(
        removed
            .resolve_endpoint("PATCH", "/render", false, Some("chain"))
            .is_err()
    );
    assert!(
        removed
            .resolve_endpoint("PATCH", "/preview", false, None)
            .is_err()
    );
    assert!(plan(&view, accounts.clone(), &matched).is_ok());
    let mut modified = matched;
    modified.endpoint.operation = "render:inspect".into();
    assert!(plan(&view, accounts, &modified).is_err());
}

#[test]
fn registered_names_capabilities_and_endpoints_share_the_frozen_platform_owner() {
    let active = published("active", "render:submit");
    let registry = active.registry();
    let builtin = ProviderKind::new("alpha").unwrap();
    let native = registry.get(&builtin).unwrap();
    assert_eq!(native.origin, &ProviderOrigin::Builtin);
    assert_eq!(native.origin.instance_id(), None);
    assert_eq!(native.origin.as_str(), "builtin");
    let listed = PublicModelId::new("listed-model").unwrap();
    assert!(native.models().contains(&listed));
    assert!(
        registry
            .resolve_model(&builtin, &listed)
            .unwrap()
            .native
            .is_some()
    );
    assert!(native.endpoints().next().is_none());
    let alias = PublicModelId::new("chain").unwrap();
    assert!(registry.resolve_model(&builtin, &alias).is_none());
    assert!(registry.resolve_model(&provider("b"), &alias).is_none());
    let entry = registry.get(&provider("a")).unwrap();
    assert_eq!(entry.origin.as_str(), "plugin");
    assert_eq!(entry.origin.instance_id(), Some("a"));
    assert_eq!(entry.origin.plugin_id(), Some("team"));
    assert_eq!(
        registry.origin(&provider("b")).unwrap().instance_id(),
        Some("b")
    );
    assert!(entry.models().contains(&alias));
    let resolved = registry.resolve_model(entry.id, &alias).unwrap();
    assert_eq!(resolved.upstream, "chat-v2");
    assert!(resolved.native.is_none());
    assert_eq!(resolved.contributions.len(), 1);
    assert_eq!(resolved.contributions[0].owner, "a");
    let matched = registry
        .resolve_endpoint("PATCH", "/render", false, Some(alias.as_str()))
        .unwrap();
    assert_eq!(&matched.provider, entry.id);
    assert!(
        entry
            .endpoints()
            .any(|endpoint| endpoint == &matched.endpoint)
    );
    assert!(
        registry
            .capabilities(entry.id, &alias)
            .any(|capabilities| capabilities
                .supports_endpoint_operation(&matched.endpoint.operation))
    );
    let next = active.clone().with_extensions(None);
    assert!(next.registry().get(entry.id).is_none());
    assert!(next.registry().endpoints().is_none());
    assert!(next.registry().resolve_model(entry.id, &alias).is_none());
    assert!(
        next.registry()
            .iter()
            .all(|item| item.origin == &ProviderOrigin::Builtin)
    );
    assert!(plan(&active, scope(&active, "key_first"), &matched).is_ok());
    assert!(plan(&next, scope(&next, "key_first"), &matched).is_err());
}

#[test]
fn conflicting_registrations_never_replace_static_or_unrelated_providers() {
    let first = published("original", "render:submit");
    let set = first.extensions().unwrap();
    let mut providers = set.providers().to_vec();
    let builtin = ProviderKind::new("alpha").unwrap();
    let mut conflict = providers[0].clone();
    conflict.owner = "duplicate".into();
    providers.push(conflict.clone());
    conflict.provider = builtin.clone();
    providers.push(conflict.clone());
    conflict.provider = ProviderKind::new("p-UPPER").unwrap();
    providers.push(conflict.clone());
    conflict.provider = provider("missing-owner");
    conflict.owner.clear();
    providers.push(conflict);
    let mut models = set.models().to_vec();
    let mut unrelated = models[1].clone();
    unrelated.owner = "duplicate".into();
    models.push(unrelated);
    let lease = Published {
        providers,
        models,
        endpoints: set.endpoints().unwrap().clone(),
    };
    let current = first
        .clone()
        .with_extensions(Some(ExtensionSetReference::new(
            ExtensionSetId::new("conflict".into()).unwrap(),
            Arc::new(lease),
        )));
    let registry = current.registry();
    assert_eq!(registry.origin(&builtin), Some(&ProviderOrigin::Builtin));
    assert!(registry.origin(&provider("a")).is_none());
    assert!(
        registry
            .origin(&ProviderKind::new("p-UPPER").unwrap())
            .is_none()
    );
    assert!(registry.origin(&provider("missing-owner")).is_none());
    assert!(
        current
            .extensions()
            .unwrap()
            .provider(&provider("a"))
            .is_none()
    );
    let endpoints = registry.endpoints().unwrap();
    assert!(!endpoints.contains("PATCH", "/tasks/42", false));
    assert!(!endpoints.contains("GET", "/events/42", true));
    assert!(endpoints.requires_model("PATCH", "/render", false));
    assert!(
        first
            .endpoints()
            .unwrap()
            .contains("GET", "/events/42", true)
    );
    assert!(
        registry
            .resolve_endpoint("PATCH", "/tasks/42", false, None)
            .is_err()
    );
    assert!(
        registry
            .resolve_endpoint("PATCH", "/render", false, Some("chain"))
            .is_err()
    );
    let name = PublicModelId::new("p-team-b/chat").unwrap();
    let matched = registry
        .resolve_endpoint("PATCH", "/render", false, Some(name.as_str()))
        .unwrap();
    assert_eq!(matched.provider, provider("b"));
    assert_eq!(
        registry
            .resolve_model(&matched.provider, &name)
            .unwrap()
            .contributions
            .len(),
        1
    );
    assert!(plan(&current, scope(&current, "key_both"), &matched).is_ok());
}

#[test]
fn service_without_models_or_accounts_is_visible_only_in_its_published_generation() {
    let base = super::snapshot::platform_snapshot();
    let service = provider("service");
    let registration = Published {
        endpoints: EndpointRegistry::new([(
            service.clone(),
            endpoint("/jobs", None, EndpointAccount::None),
        )])
        .unwrap(),
        models: vec![],
        providers: vec![ContributedProvider {
            owner: "service".into(),
            plugin_id: "jobs".into(),
            provider: service.clone(),
            models: BTreeMap::new(),
        }],
    };
    let view = base.with_extensions(Some(ExtensionSetReference::new(
        ExtensionSetId::new("standalone".into()).unwrap(),
        Arc::new(registration),
    )));
    let matched = view
        .resolve_endpoint("PATCH", "/jobs", false, None)
        .unwrap();
    assert_eq!(matched.provider, service);
    assert_eq!(matched.upstream_model, None);
    let empty = scope(&view, "key_disabled");
    assert!(plan(&view, empty.clone(), &matched).is_ok());
    let disabled = view.with_extensions(None);
    assert!(
        disabled
            .resolve_endpoint("PATCH", "/jobs", false, None)
            .is_err()
    );
    assert!(plan(&disabled, empty, &matched).is_err());
}

#[test]
fn accountless_endpoints_accept_empty_pools_but_bound_endpoints_require_unrestricted_members() {
    let view = published("services", "render:submit");
    let empty = scope(&view, "key_disabled");
    assert!(empty.provider_kinds().is_empty());
    let stream = view
        .resolve_endpoint("GET", "/events/42", true, None)
        .unwrap();
    assert!(
        view.resolve_endpoint("GET", "/events/42", false, None)
            .is_err()
    );
    assert!(plan(&view, empty.clone(), &stream).is_ok());
    let task = view
        .resolve_endpoint("PATCH", "/tasks/42", false, None)
        .unwrap();
    assert_eq!(task.parameters["id"], "42");
    assert!(plan(&view, empty, &task).is_err());
    assert!(plan(&view, scope(&view, "key_first"), &task).is_err());
    let group = AccountGroupId::new("grp_00000000000000000000000000000001").unwrap();
    let account = ProviderAccountId::new("acct_unrestricted").unwrap();
    let directory = RuntimeAccountDirectory::new(
        [(
            account.clone(),
            RuntimeAccount::new(provider("a"), [group.clone()].into()),
        )]
        .into(),
    );
    let allowed = Arc::new(FrozenAccountScope::new(
        Arc::new(directory),
        ClientRoutingScope::restricted(
            vec![RoutingGroupSnapshot::new(group.clone(), "Jobs".into())],
            [group].into(),
            [provider("a")].into(),
        )
        .unwrap(),
    ));
    assert!(
        plan(&view, allowed.clone(), &task).unwrap().candidates()[0]
            .account_scope()
            .allows(&account)
    );
    let mut changed = task;
    changed.parameters.insert("id".into(), "43".into());
    assert!(plan(&view, allowed, &changed).is_err());
}

#[test]
fn dynamic_operations_preserve_methods_parameters_and_single_use_uploads_without_logging_input() {
    let view = published("http", "render:submit");
    let matched = view
        .resolve_endpoint("PATCH", "/tasks/opaque-value", false, None)
        .unwrap();
    let payload = RawHttpPayload::new("provider-http", Bytes::from_static(b"prefix"))
        .unwrap()
        .with_upload(Box::pin(futures::stream::iter([Ok(Bytes::from_static(
            b"suffix",
        ))])));
    let request = ProviderHttpRequest::for_endpoint(
        matched.clone(),
        Some("secret=1".into()),
        vec![],
        payload,
    )
    .unwrap();
    assert_eq!(request.method(), ProviderHttpMethod::Custom);
    assert_eq!(request.endpoint(), "render:submit");
    assert_eq!(request.matched_endpoint(), Some(&matched));
    assert_eq!(request.payload().body().as_ref(), b"prefix");
    assert!(!format!("{matched:?} {request:?}").contains("opaque-value"));
    assert!(!format!("{request:?}").contains("secret=1"));
    let operation = Operation::ProviderHttp(request.clone());
    assert!(matches!(
        operation.middleware_body(),
        Err(OperationError::StreamingBody)
    ));
    let Operation::ProviderHttp(carried) = operation
        .replace_protocol_wire(None, Default::default())
        .unwrap()
    else {
        panic!("expected HTTP operation")
    };
    assert_eq!(carried.matched_endpoint(), Some(&matched));
    assert!(carried.payload().upload().unwrap().take().is_some());
    assert!(request.payload().upload().unwrap().take().is_none());
}
