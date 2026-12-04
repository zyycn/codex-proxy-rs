//! 验证 OpenAI 目录 ETag worker 的账号退避、到期恢复与取消

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::StreamExt;
use gateway_core::lifecycle::CancellationToken;
use gateway_core::operation::{GenerateRequest, Operation, ProtocolPayload};
use gateway_core::task::{WorkerContribution, WorkerDaemonContext, WorkerRunnable};
use provider_openai::credential::ImportCodexOAuthCredential;
use serde_json::{Map, json};
use tokio::time::timeout;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::admin::{
    initialized_attempt_context, initialized_provider_request, initialized_test_bundle,
};
use crate::support::{MemoryAccountStore, profile, secret};

#[tokio::test]
async fn catalog_etag_worker_retries_a_cold_account_without_restarting() {
    let account_id = "acct_catalog_etag_worker";
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_oauth_credential(ImportCodexOAuthCredential {
            account_id: account_id.to_owned(),
            name: account_id.to_owned(),
            secret: secret("at-catalog-etag-worker"),
            verified_account: profile("chatgpt-catalog-etag-worker"),
            next_refresh_at: Some(Utc::now() + chrono::Duration::minutes(30)),
            enabled: true,
        })
        .await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("x-models-etag", "models-worker-v2")
                .set_body_string(concat!(
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_etag\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[]}}\n\n"
                )),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            include_bytes!("../transport/fixtures/official_models_snapshot.json"),
            "application/json",
        ))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    let mut bundle = initialized_test_bundle(store, server.uri()).await;
    let provider = bundle.core.clone();
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model": "gpt-5.4", "input": "catalog refresh"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))])),
    ));
    let mut stream = provider
        .execute(
            initialized_provider_request(operation, account_id),
            initialized_attempt_context("req_catalog_etag_worker", account_id),
        )
        .await
        .expect("provider stream");
    while let Some(event) = stream.next().await {
        event.expect("response carrying catalog ETag");
    }
    let worker = std::mem::take(&mut bundle.workers)
        .into_iter()
        .find_map(|contribution| match contribution {
            WorkerContribution::Registration(registration)
                if registration.id.owner() == "openai-model-etag" =>
            {
                Some(registration)
            }
            _ => None,
        })
        .expect("catalog ETag worker");
    let WorkerRunnable::Daemon { task, .. } = worker.runnable else {
        panic!("catalog ETag worker must be a daemon");
    };

    let context = WorkerDaemonContext::new(CancellationToken::new());
    let run = task.run(context.clone());
    tokio::pin!(run);
    for (completed, delay_secs) in [0, 60, 120].into_iter().enumerate() {
        if delay_secs > 0 {
            tokio::time::pause();
            tokio::select! {
                result = &mut run => panic!("daemon exited during backoff: {result:?}"),
                () = context.progress_since(completed as u64) => panic!("retried before deadline"),
                () = tokio::time::sleep(Duration::from_secs(delay_secs - 1)) => {},
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::time::resume();
        }
        tokio::select! {
            result = &mut run => panic!("daemon exited before cancellation: {result:?}"),
            result = timeout(Duration::from_secs(2), context.progress_since(completed as u64)) => {
                result.expect("catalog refresh must run when due");
            }
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.url.path() == "/codex/models")
                .count(),
            completed + 1
        );
    }
    context.cancellation().cancel();
    timeout(Duration::from_secs(2), run)
        .await
        .expect("idle worker must stop on cancellation")
        .expect("cancelled worker");
}
