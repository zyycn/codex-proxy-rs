//! 混合平台 Key 的 Codex 客户端准入、目录查询和多轮生成

use super::*;
use crate::data_plane::{
    ClientPolicy, ClientRoutingScope, ConfigRevision, FrozenAccountScope, ModelCapabilities,
    PlaintextClientApiKey, ProviderKind, ProviderModel, RateLimits, RuntimeAccount,
    RuntimeAccountDirectory, RuntimeSnapshot, UpstreamModelId,
};
use gateway_core::{operation::OperationKind, settings::SettingsValues};

type Calls = Arc<Mutex<Vec<(&'static str, String)>>>;

struct RecordingProvider {
    name: &'static str,
    calls: Calls,
}

#[async_trait]
impl Provider for RecordingProvider {
    fn name(&self) -> &'static str {
        self.name
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(vec![])
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let model = request.candidate().upstream_model().unwrap().as_str();
        self.calls
            .lock()
            .unwrap()
            .push((self.name, model.to_owned()));
        if self.name == "antigravity" {
            return Err(ProviderError::new(
                ProviderErrorKind::NoEligibleAccount,
                UpstreamSendState::NotSent,
            ));
        }
        Arc::new(ChargedWebSocketProvider)
            .execute(request, context)
            .await
    }
}

async fn mixed_router(calls: Calls) -> (axum::Router, RuntimeSnapshotHandle) {
    let first = ProviderKind::new("antigravity").unwrap();
    let openai = ProviderKind::new("openai").unwrap();
    let other = ProviderKind::new("xai").unwrap();
    let directory = Arc::new(RuntimeAccountDirectory::new(
        [
            (
                ProviderAccountId::new("acct_first").unwrap(),
                RuntimeAccount::new(first.clone(), Default::default()),
            ),
            (
                ProviderAccountId::new("acct_openai").unwrap(),
                RuntimeAccount::new(openai.clone(), Default::default()),
            ),
            (
                ProviderAccountId::new("acct_api_test").unwrap(),
                RuntimeAccount::new(other.clone(), Default::default()),
            ),
        ]
        .into(),
    ));
    let policy = ClientPolicy::new(
        ClientApiKeyId::new("mixed").unwrap(),
        PlaintextClientApiKey::new("sk_mixed").unwrap(),
        Arc::new(FrozenAccountScope::new(
            directory.clone(),
            ClientRoutingScope::all_accounts(),
        )),
        true,
        RateLimits::unlimited(),
    );
    let settings = SettingsValues::new(
        2,
        "smart",
        [
            ("alias-a".into(), "model-a".into()),
            ("alias-b".into(), "model-b".into()),
        ]
        .into(),
        None,
        Some("0.179.0".into()),
    )
    .with_require_codex_client(true);
    let models = [
        (&first, "retry"),
        (&openai, "retry"),
        (&other, "retry"),
        (&openai, "model-a"),
        (&other, "model-b"),
        (&openai, "shared"),
        (&other, "shared"),
    ]
    .map(|(provider, model)| {
        ProviderModel::new(
            provider.clone(),
            UpstreamModelId::new(model).unwrap(),
            ModelCapabilities::new([OperationKind::Generate].into(), None),
        )
    });
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        settings,
        vec![first, openai, other],
        models.into(),
        vec![policy],
    )
    .unwrap()
    .with_account_directory(directory);
    let snapshots = RuntimeSnapshotHandle::new(snapshot);
    let execution = DefaultExecutionService::new(
        snapshots.clone(),
        Arc::new(SettlementPorts::default()),
        ProviderRegistry::new(["antigravity", "openai", "xai"].map(|name| {
            Arc::new(RecordingProvider {
                name,
                calls: calls.clone(),
            }) as Arc<dyn Provider>
        }))
        .unwrap(),
        Arc::new(interrupt::InterruptAdmissions::default()),
        Arc::new(UnusedContinuation),
        Arc::new(IgnoredClientApiKeyUsage),
        Arc::new(crate::support::RecordingDiagnostics::default()),
    );
    (api_router(Arc::new(execution)).await, snapshots)
}

async fn call(
    app: &axum::Router,
    path: &str,
    agent: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = if body.is_some() {
        Request::post(path)
    } else {
        Request::get(path)
    };
    let response = app
        .clone()
        .oneshot(
            request
                .header(AUTHORIZATION, "Bearer sk_mixed")
                .header("user-agent", agent)
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 16384)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn codex_policy_respects_mapped_provider_and_keeps_other_catalog_entries() {
    let calls = Calls::default();
    let (app, _) = mixed_router(calls.clone()).await;
    for (agent, status, code) in [
        ("other/1", StatusCode::FORBIDDEN, "codex_client_required"),
        (
            "codex_exec/0.178.0",
            StatusCode::BAD_REQUEST,
            "client_version_too_old",
        ),
    ] {
        let (result, models) = call(&app, "/v1/models", agent, None).await;
        assert_eq!(result, StatusCode::OK);
        let ids: Vec<_> = models["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(
            ids.contains(&"model-b") && ids.contains(&"shared"),
            "{ids:?}"
        );
        assert!(
            !ids.contains(&"model-a") && !ids.contains(&"alias-a"),
            "{ids:?}"
        );
        assert_eq!(
            call(&app, "/v1/models/model-a", agent, None).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(&app, "/v1/models/model-b", agent, None).await.0,
            StatusCode::OK
        );
        for (path, body) in [
            ("/v1/responses", json!({"model":"alias-a","input":"test"})),
            ("/v1/responses", json!({"model":"shared","input":"test"})),
            (
                "/v1/responses",
                json!({"model":"shared","input":"test","stream":true}),
            ),
            (
                "/v1/images/generations",
                json!({"model":"image","prompt":"test"}),
            ),
            (
                "/v1/providers/openai/models/model-a/count_tokens",
                json!({}),
            ),
        ] {
            let (result, body) = call(&app, path, agent, Some(body)).await;
            assert_eq!(result, status, "{path} {body}");
            assert_eq!(body["error"]["code"], code);
            if status == StatusCode::BAD_REQUEST {
                assert_eq!(body["error"]["current_version"], "0.178.0");
                assert_eq!(body["error"]["min_version"], "0.179.0");
            } else {
                assert_eq!(body["error"]["type"], "permission_error");
            }
        }
        let (result, body) = call(
            &app,
            "/v1/responses",
            agent,
            Some(json!({"model":"alias-b","input":"test"})),
        )
        .await;
        assert_eq!(result, StatusCode::OK, "{body}");
    }
    assert_eq!(
        *calls.lock().unwrap(),
        [("xai", "model-b".into()), ("xai", "model-b".into())]
    );
    assert_eq!(
        call(&app, "/v1/models/model-a", "codex_exec/0.179.0", None)
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn client_rejection_stops_at_the_selected_provider_even_on_retry() {
    let calls = Calls::default();
    let (app, _) = mixed_router(calls.clone()).await;
    for (model, first) in [("shared", None), ("retry", Some("antigravity"))] {
        for (agent, allowed) in [("codex_exec/0.179.0", true), ("other/1", false)] {
            let (result, body) = call(
                &app,
                "/v1/responses",
                agent,
                Some(json!({"model":model,"input":"test"})),
            )
            .await;
            if allowed {
                assert_eq!(result, StatusCode::OK, "{model} {body}");
            } else {
                assert_eq!(result, StatusCode::FORBIDDEN, "{model} {body}");
                assert_eq!(body["error"]["code"], "codex_client_required");
            }
            let expected: Vec<_> = first
                .into_iter()
                .chain(allowed.then_some("openai"))
                .map(|provider| (provider, model.to_owned()))
                .collect();
            assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), expected);
        }
    }
}

#[tokio::test]
async fn mixed_websocket_denies_only_openai_turns() {
    let calls = Calls::default();
    let (app, snapshots) = mixed_router(calls.clone()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut request = format!("ws://{address}/v1/responses")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(AUTHORIZATION, HeaderValue::from_static("Bearer sk_mixed"));
    let (mut socket, _) = connect_async(request).await.unwrap();
    for (model, required) in [
        ("shared", true),
        ("model-b", true),
        ("shared", false),
        ("shared", true),
    ] {
        let snapshot = snapshots.acquire().unwrap();
        if required != snapshot.settings().require_codex_client() {
            let settings = snapshot
                .settings()
                .clone()
                .with_require_codex_client(required);
            snapshots.publish(snapshot.with_settings(&settings).unwrap());
        }
        socket
            .send(ClientMessage::Text(
                json!({"type":"response.create","model":model,"input":"test"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(2), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if body["type"] == "response.metadata" {
                continue;
            }
            if model == "shared" && required {
                assert_eq!(body["type"], "error", "{body}");
                assert_eq!(body["status"], 403, "{body}");
                assert_eq!(body["error"]["code"], "codex_client_required");
                break;
            }
            assert_ne!(body["type"], "error", "{body}");
            if body["type"] == "response.completed" {
                break;
            }
        }
    }
    assert_eq!(
        *calls.lock().unwrap(),
        [("xai", "model-b".into()), ("openai", "shared".into())]
    );
    socket.close(None).await.unwrap();
    server.abort();
}
