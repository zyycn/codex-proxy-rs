//! 模型列表、详情与客户端原生目录接口的投影及访问校验测试

use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use bytes::Bytes;
use futures::future::BoxFuture;
use gateway_core::account::FastMode;
use gateway_core::engine::execution::{
    AuthenticatedClient, ClientAuthenticationError, ExecutionService, StartExecution,
    StartProviderExecution, StartedExecution,
};
use gateway_core::error::{GatewayError, GatewayErrorKind};
use gateway_core::routing::{
    ModelPresentation, ModelServiceTier, ProviderCatalogUnavailable, PublicModelDescriptor,
    PublicModelId, PublicModelProfile,
};
use tower::ServiceExt;

use super::{api_router, authenticated_client, authenticated_client_with_min_versions};

#[tokio::test]
async fn anthropic_models_use_explicit_headers_and_cursor_pagination() {
    let router = api_router(ModelsExecution::new()).await;
    for (path, id, more) in [
        ("/v1/models?limit=1", "model-a", true),
        ("/v1/models?limit=1&after_id=model-a", "model-b", false),
        ("/v1/models?limit=1&before_id=model-b", "model-a", false),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header(AUTHORIZATION, "Bearer sk_models_test")
                    .header("x-api-key", "sk_models_test")
                    .header("anthropic-version", "2023-06-01")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body["data"].as_array().unwrap().len(), 1);
        assert_eq!(body["data"][0]["type"], "model");
        assert_eq!(body["first_id"], id);
        assert_eq!(body["last_id"], id);
        assert_eq!(body["has_more"], more);
        assert!(body.get("object").is_none());
    }
    for path in [
        "/v1/models?limit=0",
        "/v1/models?limit=1001",
        "/v1/models?limit=invalid",
        "/v1/models?after_id=unknown",
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header("authorization", "Bearer sk_models_test")
                    .header("anthropic-version", "2023-06-01")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "invalid_request_error");
    }
}

#[tokio::test]
async fn anthropic_model_detail_keeps_public_model_access() {
    let router = api_router(ModelsExecution::new()).await;
    for (path, expected) in [
        ("/v1/models/model-a", StatusCode::OK),
        ("/v1/models/responses-only", StatusCode::NOT_FOUND),
        ("/v1/models/unknown", StatusCode::NOT_FOUND),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header("x-api-key", "sk_models_test")
                    .header("anthropic-version", "2023-06-01")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        if expected == StatusCode::NOT_FOUND {
            assert_eq!(body["error"]["type"], "not_found_error");
        }
        assert_eq!(
            body["type"],
            if expected == StatusCode::OK {
                "model"
            } else {
                "error"
            }
        );
    }
}

pub(super) struct ModelsExecution {
    client: AuthenticatedClient,
    presentation: Option<ModelPresentation>,
    native: Option<Result<Vec<PublicModelDescriptor>, ProviderCatalogUnavailable>>,
    requested_versions: Mutex<Vec<String>>,
    middleware: Option<Arc<crate::data_plane::middleware::RequestMiddleware>>,
}

impl ModelsExecution {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            client: authenticated_client("sk_models_test"),
            presentation: None,
            native: None,
            requested_versions: Mutex::default(),
            middleware: None,
        })
    }

    fn with_profiles() -> Arc<Self> {
        Self::with_presentation(
            ModelPresentation::new(
                Some("Grok 4.5".to_owned()),
                Some("xAI Grok 4.5 frontier model.".to_owned()),
            )
            .with_reasoning(
                Some("medium".to_owned()),
                ["low", "medium", "high", "xhigh"]
                    .map(str::to_owned)
                    .to_vec(),
            )
            .with_context_window_tokens(Some(500_000))
            .with_reasoning_summary(true)
            .with_max_context_window_tokens(Some(900_000))
            .with_image_input(true)
            .with_agent_tools(true, true)
            .with_service_tiers(vec![
                ModelServiceTier::new(
                    "priority",
                    "Fast",
                    "Route the request through Codex fast mode.",
                )
                .with_speed_tier("fast"),
            ]),
        )
    }

    fn with_presentation(presentation: ModelPresentation) -> Arc<Self> {
        Arc::new(Self {
            client: authenticated_client("sk_models_test"),
            presentation: Some(presentation),
            native: None,
            requested_versions: Mutex::default(),
            middleware: None,
        })
    }

    pub(super) fn with_cli_min(minimum: &str) -> Arc<Self> {
        Arc::new(Self {
            client: authenticated_client_with_min_versions("sk_models_test", None, Some(minimum)),
            presentation: None,
            native: None,
            requested_versions: Mutex::default(),
            middleware: None,
        })
    }

    fn with_desktop_min() -> Arc<Self> {
        Arc::new(Self {
            client: authenticated_client_with_min_versions(
                "sk_models_test",
                Some("26.825.51511"),
                None,
            ),
            presentation: None,
            native: None,
            requested_versions: Mutex::default(),
            middleware: None,
        })
    }

    fn with_require_codex_client() -> Arc<Self> {
        Arc::new(Self {
            client: authenticated_client_with_require_codex_client("sk_models_test"),
            presentation: None,
            native: None,
            requested_versions: Mutex::default(),
            middleware: None,
        })
    }

    fn profiles(&self) -> Vec<PublicModelProfile> {
        self.presentation
            .as_ref()
            .map(|presentation| {
                PublicModelProfile::new(
                    PublicModelId::new("grok-4.5").expect("model"),
                    presentation.clone(),
                )
            })
            .into_iter()
            .collect()
    }
}

impl ExecutionService for ModelsExecution {
    fn middleware_plan(
        &self,
        _: &gateway_core::engine::execution::PreparedRootExecution,
    ) -> Option<gateway_core::engine::middleware::FrozenMiddlewarePlan> {
        self.middleware
            .as_ref()
            .map(|middleware| middleware.frozen())
    }

    fn client_model_catalog<'a>(
        &'a self,
        _client: &'a AuthenticatedClient,
        protocol: &'a str,
        version: &'a str,
        _peer_route: Option<&'a axum::http::HeaderValue>,
    ) -> BoxFuture<'a, Result<Vec<PublicModelDescriptor>, ProviderCatalogUnavailable>> {
        Box::pin(async move {
            if protocol == gateway_protocol::anthropic::ANTHROPIC_PROTOCOL {
                return Ok(["model-a", "model-b"]
                    .into_iter()
                    .map(|id| {
                        PublicModelDescriptor::Adapted(PublicModelProfile::new(
                            PublicModelId::new(id).unwrap(),
                            ModelPresentation::default(),
                        ))
                    })
                    .collect());
            }
            assert_eq!(protocol, gateway_protocol::openai::OPENAI_PROTOCOL);
            self.requested_versions
                .lock()
                .expect("versions")
                .push(version.to_owned());
            self.native.clone().unwrap_or_else(|| {
                Ok(self
                    .profiles()
                    .into_iter()
                    .map(PublicModelDescriptor::Adapted)
                    .collect())
            })
        })
    }

    fn authenticate(
        &self,
        plaintext: &str,
    ) -> Result<AuthenticatedClient, ClientAuthenticationError> {
        if plaintext == "sk_models_test" {
            Ok(self.client.clone())
        } else {
            Err(ClientAuthenticationError::InvalidKey)
        }
    }

    fn public_models(&self, client: &AuthenticatedClient) -> Vec<PublicModelId> {
        ["model-a", "model-b"]
            .into_iter()
            .map(|model| PublicModelId::new(client.snapshot().mapped_model(model)).expect("model"))
            .collect()
    }

    fn contains_public_model(&self, _: &AuthenticatedClient, model: &PublicModelId) -> bool {
        matches!(model.as_str(), "model-a" | "model-b" | "responses-only")
    }

    fn start(&self, _: StartExecution) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async {
            Err(GatewayError::new(
                GatewayErrorKind::Internal,
                "models test must not start a response",
            ))
        })
    }

    fn start_provider_endpoint(
        &self,
        _: StartProviderExecution,
    ) -> BoxFuture<'_, Result<StartedExecution, GatewayError>> {
        Box::pin(async {
            Err(GatewayError::new(
                GatewayErrorKind::Internal,
                "models test must not start a provider endpoint",
            ))
        })
    }
}

fn authenticated_model_requests(path: &str) -> [Request<Body>; 3] {
    let api_key_request = Request::get(path)
        .header("x-api-key", "sk_models_test")
        .body(Body::empty())
        .expect("API key request");
    let mut dual_header_request = authorized_request(path);
    dual_header_request
        .headers_mut()
        .insert("x-api-key", "sk_models_test".parse().expect("API key"));
    [
        authorized_request(path),
        api_key_request,
        dual_header_request,
    ]
}

fn authorized_request(path: &str) -> Request<Body> {
    Request::get(path)
        .header(AUTHORIZATION, "Bearer sk_models_test")
        .body(Body::empty())
        .expect("build models request")
}

#[tokio::test]
async fn request_settings_reach_query_terminal_without_mutating_authenticated_baseline() {
    let mut execution = ModelsExecution::new();
    Arc::get_mut(&mut execution).unwrap().middleware =
        Some(Arc::new(crate::data_plane::middleware::RequestMiddleware {
            settings: Some(|settings| {
                let mut runtime = serde_json::to_value(&settings.runtime).unwrap();
                runtime["model_mappings"] = serde_json::json!({"model-a":"plugin-model"});
                runtime["key_queue_timeout_seconds"] = serde_json::json!(30);
                runtime["account_queue_timeout_seconds"] = serde_json::json!(30);
                runtime["switch_account_on_queue_failure"] = serde_json::json!(false);
                settings.runtime = serde_json::from_value(runtime).unwrap();
                settings.fast_mode = Some(FastMode::Disabled);
            }),
            ..Default::default()
        }));
    let app = api_router(execution.clone()).await;
    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(authorized_request("/v1/models"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"][0]["id"], "plugin-model");
        assert_eq!(body["data"][1]["id"], "model-b");
        assert_eq!(
            execution.client.snapshot().mapped_model("model-a"),
            "model-a"
        );
        assert_ne!(
            execution
                .client
                .policy()
                .account_scope()
                .fast_mode_override(),
            Some(FastMode::Disabled)
        );
    }
}

#[tokio::test]
async fn model_queries_enter_the_same_chain_after_auth_and_hold_generation_until_body_end() {
    use std::sync::atomic::Ordering;

    let middleware = Arc::new(crate::data_plane::middleware::RequestMiddleware::default());
    let mut execution = ModelsExecution::new();
    Arc::get_mut(&mut execution).unwrap().middleware = Some(middleware.clone());
    let app = api_router(execution).await;
    let unauthenticated = Request::get("/v1/models").body(Body::empty()).unwrap();
    assert_eq!(
        app.clone().oneshot(unauthenticated).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(middleware.endpoints.lock().unwrap().is_empty());

    for (path, status) in [
        ("/v1/models", StatusCode::OK),
        ("/v1/models/model-a", StatusCode::OK),
        ("/v1/models/hidden-model", StatusCode::NOT_FOUND),
    ] {
        let response = app.clone().oneshot(authorized_request(path)).await.unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["x-request-middleware"], "applied");
        assert_eq!(middleware.live_leases.load(Ordering::SeqCst), 1);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(!body.is_empty());
        assert_eq!(middleware.live_leases.load(Ordering::SeqCst), 0);
    }
    assert_eq!(
        *middleware.endpoints.lock().unwrap(),
        [
            "/v1/models",
            "/v1/models/model-a",
            "/v1/models/hidden-model"
        ]
    );
}

#[tokio::test]
async fn model_query_middleware_short_circuit_sets_json_content_type_without_calling_terminal() {
    let middleware = Arc::new(
        crate::data_plane::middleware::RequestMiddleware::default().with_json_short_circuit(
            Bytes::from_static(br#"{"object":"list","data":[],"source":"middleware"}"#),
        ),
    );
    let mut execution = ModelsExecution::new();
    Arc::get_mut(&mut execution).unwrap().middleware = Some(middleware);

    let response = api_router(execution.clone())
        .await
        .oneshot(authorized_request(
            "/v1/models?client_version=0.154.0-alpha.3",
        ))
        .await
        .expect("short-circuit response");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("short-circuit body");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).expect("short-circuit JSON"),
        serde_json::json!({"object":"list","data":[],"source":"middleware"})
    );
    assert!(
        execution
            .requested_versions
            .lock()
            .expect("versions")
            .is_empty(),
        "terminal catalog lookup must not run after middleware short circuit"
    );
}

#[tokio::test]
async fn native_catalog_projects_only_authorized_programs_per_alias_and_preserves_unknown_fields() {
    use gateway_core::operation::Feature;
    use gateway_protocol::request::Daybreak;
    use serde_json::json;
    let original = json!({
        "slug":"gpt-native",
        "available_access_programs":{"cyber":["standard","future","daybreak_red"],"daybreak_availability":"available","extra":true},
    });
    let entries = [
        ("both", vec![Daybreak::Blue, Daybreak::Red]),
        ("blue", vec![Daybreak::Blue]),
        ("none", vec![]),
    ]
    .into_iter()
    .map(|(name, tiers)| PublicModelDescriptor::Native {
        model: PublicModelId::new(name).unwrap(),
        payload: gateway_core::operation::RawJsonPayload::new(
            "codex",
            serde_json::to_vec(&original).unwrap().into(),
        )
        .unwrap(),
        features: tiers.into_iter().map(Feature::Daybreak).collect(),
    })
    .collect();
    let response = api_router(Arc::new(ModelsExecution {
        client: authenticated_client("sk_models_test"),
        presentation: None,
        native: Some(Ok(entries)),
        requested_versions: Mutex::default(),
        middleware: None,
    }))
    .await
    .oneshot(authorized_request("/v1/models?client_version=0.154.0"))
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let models = &value["models"];
    assert_eq!(
        models[0]["available_access_programs"]["cyber"],
        json!(["standard", "future", "daybreak_red", "daybreak_blue"])
    );
    assert_eq!(
        models[1]["available_access_programs"],
        json!({"cyber":["standard","future","daybreak_blue"],"daybreak_availability":"available","extra":true})
    );
    assert_eq!(
        models[2]["available_access_programs"],
        json!({"cyber":["standard","future"],"extra":true})
    );
}

#[tokio::test]
async fn native_catalog_preserves_upstream_fields_except_alias_and_group_subagent_policy() {
    let original = serde_json::json!({
        "slug": "gpt-native", "display_name": "Official name", "priority": 47,
        "input_modalities": ["text", "image", "audio"],
        "base_instructions": "Official instructions\nDo not replace.",
        "model_messages": {"token_budget": "upstream template", "future_section": [null, {"a": true}]},
        "service_tiers": [{"id": "priority", "name": "Fast", "description": "Official speed tier"}],
        "tool_mode": "code_mode_only", "use_responses_lite": true, "multi_agent_version": "v2",
        "supports_reasoning_summary_parameter": true, "default_reasoning_summary": "detailed",
        "future_field": {"nested": [1, null, "value"]}, "explicit_null": null
    });
    let entry = |model: &str| PublicModelDescriptor::Native {
        features: Default::default(),
        model: PublicModelId::new(model).expect("model"),
        payload: gateway_core::operation::RawJsonPayload::new(
            "codex",
            serde_json::to_vec(&original).expect("JSON").into(),
        )
        .expect("payload"),
    };
    for (allowed, client) in [
        (true, authenticated_client("sk_models_test")),
        (
            false,
            super::group_permissions::execution()
                .authenticate("sk_group_permissions")
                .unwrap(),
        ),
    ] {
        let execution = Arc::new(ModelsExecution {
            client,
            presentation: None,
            native: Some(Ok(vec![entry("gpt-native"), entry("my-alias")])),
            requested_versions: Mutex::default(),
            middleware: None,
        });
        let response = api_router(execution.clone())
            .await
            .oneshot(authorized_request(
                "/v1/models?client_version=0.154.0-alpha.3",
            ))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        assert!(response.headers().get("etag").is_none());
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        let mut expected = original.clone();
        if !allowed {
            expected["multi_agent_version"] = serde_json::json!("disabled");
        }
        assert_eq!(value["models"][0], expected);
        let mut alias = expected;
        alias["slug"] = serde_json::json!("my-alias");
        assert_eq!(value["models"][1], alias);
        assert_eq!(
            *execution.requested_versions.lock().expect("versions"),
            ["0.154.0-alpha.3"]
        );
    }
}

#[tokio::test]
async fn native_catalog_failure_does_not_publish_a_synthetic_or_empty_success() {
    let execution = Arc::new(ModelsExecution {
        client: authenticated_client("sk_models_test"),
        presentation: None,
        native: Some(Err(ProviderCatalogUnavailable)),
        requested_versions: Mutex::default(),
        middleware: None,
    });
    for request in authenticated_model_requests("/v1/models?client_version=0.154.0") {
        let response = api_router(execution.clone())
            .await
            .oneshot(request)
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(value["error"]["code"], "model_catalog_unavailable");
        assert!(value.get("models").is_none());
    }
}

#[tokio::test]
async fn catalog_rejects_unbounded_or_control_character_versions_before_fetching() {
    for version in [
        "x".repeat(65),
        "0.154.0%0A".to_owned(),
        "0.154.0%20".to_owned(),
    ] {
        let execution = ModelsExecution::new();
        let response = api_router(execution.clone())
            .await
            .oneshot(authorized_request(&format!(
                "/v1/models?client_version={version}"
            )))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            execution
                .requested_versions
                .lock()
                .expect("versions")
                .is_empty()
        );
    }
}

#[tokio::test]
async fn models_should_encode_the_service_visible_catalog() {
    let response = api_router(ModelsExecution::new())
        .await
        .oneshot(authorized_request("/v1/models"))
        .await
        .expect("list models response");
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read models body");
    let value: serde_json::Value = serde_json::from_slice(&body).expect("models JSON");

    assert_eq!(
        value,
        serde_json::json!({
            "object": "list",
            "data": [
                {"id":"model-a","object":"model","created":1700000000_i64,"owned_by":"gateway"},
                {"id":"model-b","object":"model","created":1700000000_i64,"owned_by":"gateway"}
            ]
        })
    );
}

#[tokio::test]
async fn models_apply_the_cli_minimum_only_to_recognized_clients() {
    let router = api_router(ModelsExecution::with_cli_min("0.40.0")).await;
    for (agent, rejection) in [
        (
            "codex_cli_rs/0.39.0 (Linux; x86_64)",
            Some(("client_version_too_old", Some("0.39.0"))),
        ),
        (
            "codex-cli/not-a-version",
            Some(("client_version_unavailable", None)),
        ),
        ("codex_cli_rs/0.40.0 (Linux; x86_64)", None),
        ("curl/8.14.1", None),
    ] {
        let request = Request::get("/v1/models")
            .header(AUTHORIZATION, "Bearer sk_models_test")
            .header("user-agent", agent)
            .body(Body::empty())
            .expect("build models request");
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("list models response");
        let Some((code, current)) = rejection else {
            assert_eq!(response.status(), StatusCode::OK, "{agent}");
            continue;
        };
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{agent}");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read version rejection body");
        let value: serde_json::Value =
            serde_json::from_slice(&body).expect("version rejection JSON");
        let error = &value["error"];
        assert_eq!(error["code"], code, "{agent}");
        assert_eq!(error["client"], "codex_cli", "{agent}");
        assert_eq!(
            error["current_version"],
            serde_json::json!(current),
            "{agent}"
        );
        assert_eq!(error["min_version"], "0.40.0", "{agent}");
    }
}

#[tokio::test]
async fn models_should_reject_desktop_below_its_configured_min() {
    let request = Request::get("/v1/models")
        .header(AUTHORIZATION, "Bearer sk_models_test")
        .header("originator", "Codex Desktop")
        .header("version", "26.825.50000")
        .header("user-agent", "codex_cli_rs/99.0.0 (Codex Desktop)")
        .body(Body::empty())
        .expect("build models request");
    let response = api_router(ModelsExecution::with_desktop_min())
        .await
        .oneshot(request)
        .await
        .expect("list models response");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read version rejection body");
    let value: serde_json::Value = serde_json::from_slice(&body).expect("version rejection JSON");
    assert_eq!(value["error"]["code"], "client_version_too_old");
    assert_eq!(value["error"]["client"], "codex_desktop");
    assert_eq!(value["error"]["current_version"], "26.825.50000");
    assert_eq!(value["error"]["min_version"], "26.825.51511");
}

#[tokio::test]
async fn models_should_reject_unknown_clients_when_require_codex_client_is_enabled() {
    let router = api_router(ModelsExecution::with_require_codex_client()).await;
    for (agent, expected) in [
        ("codex_cli_rs/0.152.0 (Linux; x86_64)", StatusCode::OK),
        (
            "Codex Desktop/0.152.0 (iOS; arm64) unknown (codex_chatgpt_ios_remote; 1.2.3)",
            StatusCode::OK,
        ),
        ("curl/8.14.1", StatusCode::FORBIDDEN),
    ] {
        let request = Request::get("/v1/models")
            .header(AUTHORIZATION, "Bearer sk_models_test")
            .header("user-agent", agent)
            .body(Body::empty())
            .expect("build models request");
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("list models response");
        assert_eq!(response.status(), expected, "{agent}");
        if expected == StatusCode::FORBIDDEN {
            let body = to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("read codex client required body");
            let value: serde_json::Value =
                serde_json::from_slice(&body).expect("codex client required JSON");
            assert_eq!(value["error"]["code"], "codex_client_required", "{agent}");
        }
    }
}

#[tokio::test]
async fn models_should_encode_provider_profiles_for_current_codex_clients() {
    let response = api_router(ModelsExecution::with_profiles())
        .await
        .oneshot(authorized_request("/v1/models?client_version=0.145.0"))
        .await
        .expect("list Codex models response");
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read Codex models body");
    let value: serde_json::Value = serde_json::from_slice(&body).expect("models JSON");
    let model = &value["models"][0];

    assert_eq!(
        value
            .as_object()
            .map(|catalog| catalog.keys().map(String::as_str).collect::<Vec<_>>()),
        Some(vec!["models"])
    );
    assert_eq!(model["slug"], "grok-4.5");
    assert_eq!(model["default_reasoning_level"], "medium");
    assert_eq!(model["supports_reasoning_summary_parameter"], true);
    assert_eq!(model["default_reasoning_summary"], "auto");
    assert_eq!(model["context_window"], 500_000);
    assert_eq!(model["max_context_window"], 900_000);
    assert_eq!(model["apply_patch_tool_type"], "freeform");
    assert_eq!(model["additional_speed_tiers"], serde_json::json!(["fast"]));
    assert_eq!(
        model["service_tiers"],
        serde_json::json!([{
            "id": "priority",
            "name": "Fast",
            "description": "Route the request through Codex fast mode."
        }])
    );
    assert_eq!(
        model["supported_reasoning_levels"],
        serde_json::json!([
            {
                "effort": "low",
                "description": "Fast responses with lighter reasoning"
            },
            {
                "effort": "medium",
                "description": "Balances speed and reasoning depth for everyday tasks"
            },
            {
                "effort": "high",
                "description": "Greater reasoning depth for complex problems"
            },
            {
                "effort": "xhigh",
                "description": "Extra high reasoning depth for complex problems"
            }
        ])
    );
}

#[tokio::test]
async fn models_should_keep_reasoning_effort_independent_from_summary_support() {
    for summary in [None, Some(false), Some(true)] {
        let mut presentation = ModelPresentation::default()
            .with_reasoning(Some("low".into()), vec!["low".into(), "high".into()]);
        if let Some(summary) = summary {
            presentation = presentation.with_reasoning_summary(summary);
        }
        let response = api_router(ModelsExecution::with_presentation(presentation))
            .await
            .oneshot(authorized_request("/v1/models?client_version=0.166.0"))
            .await
            .expect("Codex catalog response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let model = &value["models"][0];
        assert_eq!(model["default_reasoning_level"], "low");
        assert_eq!(model["supported_reasoning_levels"][1]["effort"], "high");
        assert_eq!(
            model["supports_reasoning_summary_parameter"],
            summary.unwrap_or(false)
        );
        assert_eq!(
            model["default_reasoning_summary"],
            if summary == Some(true) {
                "auto"
            } else {
                "none"
            }
        );
    }
}

#[tokio::test]
async fn models_should_preserve_unknown_context_windows() {
    for (context_window, max_context_window) in
        [(None, None), (Some(272_000), None), (None, Some(872_000))]
    {
        let presentation = ModelPresentation::default()
            .with_context_window_tokens(context_window)
            .with_max_context_window_tokens(max_context_window);
        let response = api_router(ModelsExecution::with_presentation(presentation))
            .await
            .oneshot(authorized_request("/v1/models?client_version=0.145.0"))
            .await
            .expect("list Codex models response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read Codex models body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("models JSON");
        let model = &value["models"][0];

        assert_eq!(model["context_window"], serde_json::json!(context_window));
        assert_eq!(
            model["max_context_window"],
            serde_json::json!(max_context_window)
        );
    }
}

#[tokio::test]
async fn models_should_keep_the_codex_contract_when_profiles_are_empty() {
    for request in authenticated_model_requests("/v1/models?client_version=0.145.0") {
        let response = api_router(ModelsExecution::new())
            .await
            .oneshot(request)
            .await
            .expect("list empty Codex models response");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read empty Codex models body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("Codex models JSON");

        assert_eq!(value, serde_json::json!({ "models": [] }));
    }
}

#[tokio::test]
async fn models_with_provider_profiles_should_keep_the_openai_list_contract() {
    for request in authenticated_model_requests("/v1/models") {
        let response = api_router(ModelsExecution::with_profiles())
            .await
            .oneshot(request)
            .await
            .expect("list compatible models response");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read compatible models body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("models JSON");

        assert_eq!(
            value,
            serde_json::json!({
                "object": "list",
                "data": [
                    {"id":"model-a","object":"model","created":1700000000_i64,"owned_by":"gateway"},
                    {"id":"model-b","object":"model","created":1700000000_i64,"owned_by":"gateway"}
                ]
            })
        );
    }
}

#[tokio::test]
async fn model_detail_should_keep_the_official_path_id_contract() {
    for request in authenticated_model_requests("/v1/models/responses-only") {
        let response = api_router(ModelsExecution::new())
            .await
            .oneshot(request)
            .await
            .expect("model detail response");

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("model body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("model JSON");
        assert_eq!(value["id"], "responses-only");
        assert_eq!(value["object"], "model");
    }
}

#[tokio::test]
async fn model_detail_should_hide_unknown_models() {
    let response = api_router(ModelsExecution::new())
        .await
        .oneshot(authorized_request("/v1/models/model-private"))
        .await
        .expect("unknown model response");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn models_should_authenticate_before_applying_the_version_gate() {
    let response = api_router(ModelsExecution::with_cli_min("0.40.0"))
        .await
        .oneshot(
            Request::get("/v1/models")
                .header("user-agent", "codex_cli_rs/0.1.0 (Linux; x86_64)")
                .body(Body::empty())
                .expect("build unauthenticated request"),
        )
        .await
        .expect("unauthenticated models response");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
