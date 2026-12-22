//! Responses HTTP 与 WS 共用会话保护，拒绝发生在并发准入之前

use super::*;
use gateway_core::{
    engine::session_protection::{
        SessionFailureLimits, SessionProtectionKey, SessionProtectionState, SessionProtectionStore,
    },
    error::TransientRetryPolicy,
    upstream::UpstreamFailureFields,
};
use uuid::Uuid;

#[derive(Default)]
struct Sessions {
    admissions: AtomicUsize,
    attempts: AtomicUsize,
    failures: AtomicUsize,
    first_failure: std::sync::OnceLock<Uuid>,
    unmatched: bool,
    cleared: AtomicUsize,
}

impl SessionProtectionStore for Sessions {
    fn load<'a>(
        &'a self,
        key: &'a SessionProtectionKey,
    ) -> BoxFuture<'a, Result<SessionProtectionState, StoreError>> {
        Box::pin(async move {
            assert_eq!(key.client_key_id.as_str(), "key_api_test");
            Ok(match key.session_id.as_str() {
                "root" if self.failures.load(Ordering::SeqCst) >= 2 => {
                    SessionProtectionState::Frozen(Duration::from_millis(1250))
                }
                "unavailable" => {
                    return Err(StoreError::new(
                        gateway_core::error::StoreErrorKind::Unavailable,
                    ));
                }
                "other" => SessionProtectionState::Active {
                    last_failure: Some(Uuid::from_u128(1)),
                },
                "root" => SessionProtectionState::Active { last_failure: None },
                _ => panic!("unexpected session identity"),
            })
        })
    }

    fn failure<'a>(
        &'a self,
        key: &'a SessionProtectionKey,
        version: Uuid,
        limits: SessionFailureLimits,
    ) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            assert_eq!(key.session_id, "root");
            assert_eq!(limits.threshold, 2);
            // 并发成功只能清理其准入时看到的失败，同一请求的下一次重试也需要独立版本
            if let Err(next) = self.first_failure.set(version) {
                assert_ne!(self.first_failure.get(), Some(&next));
            }
            Ok(self.failures.fetch_add(1, Ordering::SeqCst) + 1 >= 2)
        })
    }

    fn success<'a>(
        &'a self,
        key: &'a SessionProtectionKey,
        expected: Uuid,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            assert_eq!(key.session_id, "other");
            assert_eq!(expected, Uuid::from_u128(1));
            self.cleared.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

impl ClientAdmissionPort for Sessions {
    fn abandon(&self, _: &ClientApiKeyId, _: &ModelRequestId) {}
    fn admit(
        &self,
        _: ClientAdmissionRequest,
    ) -> BoxFuture<'_, Result<ClientAdmissionDecision, ClientAdmissionError>> {
        self.admissions.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(ClientAdmissionDecision::Granted) })
    }
    fn release<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a ModelRequestId,
    ) -> BoxFuture<'a, Result<bool, ClientAdmissionError>> {
        Box::pin(async { Ok(true) })
    }
    fn restore(
        &self,
        _: ClientAdmissionRecovery,
    ) -> BoxFuture<'_, Result<ClientAdmissionRestoreResult, ClientAdmissionError>> {
        Box::pin(async { unreachable!() })
    }
}

#[async_trait]
impl Provider for Sessions {
    fn name(&self) -> &'static str {
        "openai"
    }
    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }
    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(Vec::new())
    }
    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        let index = self.attempts.fetch_add(1, Ordering::SeqCst);
        if index >= 2 {
            return Arc::new(ChargedWebSocketProvider)
                .execute(request, context)
                .await;
        }
        let candidate = request.candidate();
        let metadata = ProviderCallMetadata::new(
            candidate.provider().clone(),
            candidate.upstream_model().unwrap().clone(),
            ProviderAccountId::new("acct_api_test").unwrap(),
            UpstreamTransport::new("http").unwrap(),
        );
        let error = ProviderError::new(ProviderErrorKind::Unavailable, UpstreamSendState::Sent)
            .with_status(503)
            .with_client_visible_upstream_response(
                gateway_core::error::ClientVisibleUpstreamResponse::new(
                    503,
                    Some(b"application/json".to_vec()),
                    Bytes::from_static(
                        br#"{"error":{"code":"busy","message":"Original upstream response."}}"#,
                    ),
                ),
            )
            .with_replay_safe()
            .with_upstream_failure_fields(UpstreamFailureFields {
                status: (!self.unmatched).then_some(503),
                code: (!self.unmatched && index == 0).then(|| "busy".to_owned()),
                error_type: None,
                message: None,
            })
            .with_transient_retry(
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                TransientRetryPolicy::RetryThenReturnError,
            );
        Ok(ProviderStream::new(
            metadata,
            futures::stream::iter([Err(error)]),
            (),
        ))
    }
}

async fn router(sessions: Arc<Sessions>) -> axum::Router {
    let snapshot = snapshot("sk_freeze", "openai");
    let policy = serde_json::from_value(json!({
        "enabled": true, "rules": [
            {"id":"one","name":"busy","conditions":[{"field":"code","operator":"equals","values":["busy"]}]},
            {"id":"two","name":"status","conditions":[{"field":"status","operator":"equals","values":["503"]}]}
        ],
        "threshold":2, "windowSeconds":600, "durationSeconds":3600, "message":"请在 {remaining_seconds} 秒后重试"
    })).unwrap();
    let settings = snapshot
        .settings()
        .clone()
        .with_session_error_protection(policy, 1)
        .with_max_same_account_retries(5);
    let execution = DefaultExecutionService::new(
        RuntimeSnapshotHandle::new(snapshot.with_settings(&settings).unwrap()),
        Arc::new(SettlementPorts::default()),
        ProviderRegistry::new([sessions.clone() as Arc<dyn Provider>]).unwrap(),
        sessions.clone(),
        Arc::new(UnusedContinuation),
        Arc::new(IgnoredClientApiKeyUsage),
        Arc::new(crate::support::RecordingDiagnostics::default()),
    )
    .with_session_protection(sessions);
    api_router(Arc::new(execution)).await
}

fn http(stream: bool, model: &str) -> Request<Body> {
    Request::post("/v1/responses")
        .header(AUTHORIZATION, "Bearer sk_freeze")
        .header("content-type", "application/json")
        .header(
            "x-codex-turn-metadata",
            r#"{"session_id":"root","thread_id":"child"}"#,
        )
        .body(Body::from(
            json!({"model":model,"input":"hello","stream":stream}).to_string(),
        ))
        .unwrap()
}

fn assert_frozen(value: &Value) {
    assert_eq!(value["error"]["type"], "invalid_request_error");
    assert_eq!(value["error"]["code"], "session_frozen");
    assert_eq!(value["error"]["message"], "请在 2 秒后重试");
}

#[tokio::test]
async fn unmatched_facts_and_unavailable_storage_preserve_the_normal_retry_budget() {
    for (id, unmatched, cleared) in [("other", true, 1), ("unavailable", false, 0)] {
        let sessions = Arc::new(Sessions {
            unmatched,
            ..Default::default()
        });
        let app = router(sessions.clone()).await;
        let mut request = http(false, "model-a");
        request.headers_mut().remove("x-codex-turn-metadata");
        request
            .headers_mut()
            .insert("session_id", HeaderValue::from_static(id));
        let response = app.oneshot(request).await.unwrap();
        assert!(response.status().is_success());
        assert_eq!(sessions.attempts.load(Ordering::SeqCst), 3);
        assert_eq!(sessions.failures.load(Ordering::SeqCst), 0);
        assert_eq!(sessions.cleared.load(Ordering::SeqCst), cleared);
    }
}

#[tokio::test]
async fn threshold_stops_retry_and_blocks_only_later_requests_across_transports() {
    let sessions = Arc::new(Sessions::default());
    let app = router(sessions.clone()).await;
    let first = app.clone().oneshot(http(false, "model-a")).await.unwrap();
    assert_eq!(first.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = axum::body::to_bytes(first.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["message"],
        "Original upstream response."
    );
    assert_eq!(sessions.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(sessions.failures.load(Ordering::SeqCst), 2);
    for stream in [true, false] {
        let response = app.clone().oneshot(http(stream, "model-b")).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()["retry-after"], "2");
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_frozen(&serde_json::from_slice(&bytes).unwrap());
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut request = format!("ws://{address}/v1/responses")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(AUTHORIZATION, HeaderValue::from_static("Bearer sk_freeze"));
    request
        .headers_mut()
        .insert("session_id", HeaderValue::from_static("root"));
    let (mut socket, _) = connect_async(request).await.unwrap();
    for id in ["root", "other"] {
        socket
            .send(ClientMessage::Text(
                json!({
                    "type":"response.create","model":"model-a","input":"hello",
                    "client_metadata":{"session_id":id}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(3), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let value: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            if id == "root" {
                assert_eq!(value["status"], 400);
                assert_eq!(value["headers"]["retry-after"], "2");
                assert_frozen(&value);
                assert_eq!(sessions.admissions.load(Ordering::SeqCst), 1);
                break;
            }
            assert_ne!(value["type"], "error");
            if value["type"] == "response.completed" {
                break;
            }
        }
    }
    assert_eq!(sessions.cleared.load(Ordering::SeqCst), 1);
    assert_eq!(sessions.attempts.load(Ordering::SeqCst), 3);
    socket.close(None).await.unwrap();
    server.abort();
}
