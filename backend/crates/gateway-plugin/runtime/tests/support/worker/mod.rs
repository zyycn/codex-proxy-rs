//! 真实子进程协议对端；只依赖公开 SDK，Cargo 为集成测试构建此辅助二进制

use std::{
    collections::BTreeMap,
    io::Write as _,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use gateway_plugin_sdk::{
    ErrorCode, Frame, Message, PluginFault, Stage,
    client::{read_frame, write_frame},
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};

use gateway_plugin_sdk::call::{
    model::{ExecutionEvent, WireEvent, WirePayload},
    provider,
    upstream_adapter::{UpstreamAdapterEvent, UpstreamAdapterRequest},
};

mod endpoint;
mod scheduled;

type CallbackResult = Result<(Value, Vec<u8>), PluginFault>;
struct PendingCallback {
    parent: u64,
    response: Option<oneshot::Sender<CallbackResult>>,
}

// 仅限测试的策略。依据现有失败率和首输出时延批量决策，无需再访问宿主
fn schedule_by_signals(
    request: &gateway_plugin_sdk::call::policy::AccountScheduleRequest,
) -> Value {
    let rules = request
        .candidates
        .iter()
        .filter_map(|candidate| {
            let account_id = &candidate.account_id;
            if candidate
                .failure_rate_basis_points
                .is_some_and(|rate| rate >= 5000)
            {
                Some(json!({"action":"exclude","account_id":account_id}))
            } else if candidate
                .first_output_latency_ms
                .is_some_and(|ms| ms >= 1000)
            {
                Some(json!({"action":"delay","account_id":account_id,"delay_ms":5000}))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    json!({"decision":"delegate","rules":rules})
}

fn record_startup(configuration: &Value) -> usize {
    let Some(path) = configuration.get("startup_marker").and_then(Value::as_str) else {
        return 0;
    };
    let startup = std::fs::read_to_string(path)
        .map(|content| content.lines().count())
        .unwrap_or_default();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    serde_json::to_writer(&mut file, &json!({"startup":startup + 1})).unwrap();
    file.write_all(b"\n").unwrap();
    startup
}

#[derive(Default)]
struct Credits {
    available: Mutex<(u64, u64)>,
    changed: Notify,
}

impl Credits {
    async fn take_up_to(&self, maximum: usize) -> usize {
        loop {
            let changed = self.changed.notified();
            {
                let mut available = self.available.lock().await;
                if available.0 > 0 && available.1 > 0 {
                    let bytes = available.0.min(maximum as u64);
                    available.0 -= bytes;
                    available.1 -= 1;
                    return bytes as usize;
                }
            }
            changed.await;
        }
    }

    async fn grant(&self, bytes: u32, frames: u32) {
        let mut available = self.available.lock().await;
        available.0 += u64::from(bytes);
        available.1 += u64::from(frames);
        self.changed.notify_one();
    }
}

struct Peer {
    registration: gateway_plugin_sdk::call::registration::Registration,
    configuration: Value,
    output: mpsc::Sender<Frame>,
    callbacks: Mutex<BTreeMap<u64, PendingCallback>>,
    next_callback: AtomicU64,
    resumptions: Mutex<BTreeMap<u64, oneshot::Sender<()>>>,
    streams: Mutex<BTreeMap<u64, Arc<Credits>>>,
}

impl Peer {
    async fn data_queries(&self, id: u64) -> Option<Vec<Value>> {
        let queries = self.configuration["data_queries"].as_array()?;
        let mut results: Vec<Value> = Vec::with_capacity(queries.len());
        for query in queries {
            let method = query["method"].as_str().unwrap();
            let metadata_query = method == "host.keys.list" || query.get("params").is_some();
            let result = self
                .callback_payload(
                    id,
                    method,
                    if metadata_query {
                        query.get("params").unwrap_or(&query["query"]).clone()
                    } else {
                        json!({})
                    },
                    if metadata_query {
                        query["body"]
                            .as_str()
                            .map_or_else(Vec::new, |body| body.as_bytes().to_vec())
                    } else if let Some(index) = query["query_from_account"].as_u64() {
                        // 管理调用使用前一次保存返回的真实账号标识和乐观锁版本
                        let account = &results[usize::try_from(index).unwrap()];
                        let body = if method == provider::PROVIDER_CREDENTIAL {
                            json!({
                                "account_id": account["account_id"].as_str().unwrap(),
                                "credential_revision": account["credential_revision"].as_u64().unwrap(),
                            })
                        } else {
                            let mut body = query["query"].clone();
                            body["expected_revision"] = json!(account["revision"].as_u64().unwrap());
                            if body["account_id"] == "$account" {
                                body["account_id"] = json!(account["account_id"].as_str().unwrap());
                            }
                            body
                        };
                        serde_json::to_vec(&body).unwrap()
                    } else {
                        serde_json::to_vec(&query["query"]).unwrap()
                    },
                )
                .await;
            results.push(match result {
                Ok((metadata, payload)) => {
                    if metadata_query {
                        assert!(payload.is_empty());
                        metadata
                    } else {
                        assert_eq!(metadata, json!({}));
                        let value = serde_json::from_slice::<Value>(&payload).unwrap();
                        if method == provider::PROVIDER_CREDENTIAL {
                            Value::Bool(value == query["expected_credential"])
                        } else {
                            value
                        }
                    }
                }
                Err(error) => json!({"error":error.code}),
            });
        }
        Some(results)
    }

    async fn resource_fixture(
        &self,
        id: u64,
        method: &str,
        value: Value,
    ) -> Result<Value, PluginFault> {
        let reply = self
            .callback_payload(id, method, json!({}), serde_json::to_vec(&value).unwrap())
            .await;
        if self.configuration["maintenance_fixture"] == true {
            self.append_observation_marker(
                "maintenance_marker",
                &json!({"phase":"callback", "method":method, "error":reply.as_ref().err().map(|error| error.code)}),
            );
        }
        let (result, payload) = reply?;
        assert_eq!(result, json!({}));
        Ok(serde_json::from_slice(&payload).unwrap())
    }

    async fn reconcile_fixture(&self, id: u64) -> Result<(), PluginFault> {
        self.append_observation_marker("maintenance_marker", &json!({"phase":"start"}));
        let group = self
            .resource_fixture(
                id,
                "host.groups.ensure",
                json!({"resource_key":"pool", "name":"plugin fixture group", "color":"#2563EBFF"}),
            )
            .await?;
        if let Some(path) = self.configuration["maintenance_fail_once"].as_str()
            && !std::path::Path::new(path).exists()
        {
            std::fs::write(path, "failed").unwrap();
            return Err(PluginFault::new(ErrorCode::Fault, "fixture retry"));
        }
        let mut cursor = Value::Null;
        loop {
            let page = self
                .resource_fixture(
                    id,
                    "host.data.accounts.list",
                    json!({"cursor":cursor, "limit":100}),
                )
                .await?;
            let accounts: Vec<_> = page["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|account| account["account_id"].clone())
                .collect();
            self.resource_fixture(
                id,
                "host.groups.change_members",
                json!({"resource_key":"pool", "add":accounts}),
            )
            .await?;
            cursor = page["next_cursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        let key = self.resource_fixture(id, "host.keys.ensure", json!({"resource_key":"key", "name":"plugin fixture key", "group_resource_keys":["pool"], "daily_limit_usd":"1", "weekly_limit_usd":"5"})).await?;
        self.append_observation_marker(
            "maintenance_marker",
            &json!({"phase":"done", "group":group["id"], "key":key["id"]}),
        );
        Ok(())
    }

    async fn log_fixture(&self, id: u64) {
        let Some(entries) = self
            .configuration
            .get("log_entries")
            .and_then(Value::as_array)
        else {
            return;
        };
        let mut results = Vec::new();
        for entry in entries {
            if let Some(delay) = entry.get("delay_ms").and_then(Value::as_u64) {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            for _ in 0..entry.get("repeat").and_then(Value::as_u64).unwrap_or(1) {
                let payload = if entry["with_payload"] == true {
                    vec![1]
                } else {
                    vec![]
                };
                results.push(
                    match self
                        .callback_payload(id, "host.log", entry["params"].clone(), payload)
                        .await
                    {
                        Ok((result, _)) => result,
                        Err(error) => json!({"error":error.code}),
                    },
                );
            }
        }
        self.append_observation_marker("log_marker", &json!(results));
    }

    fn append_observation_marker(&self, field: &str, value: &Value) {
        let Some(path) = self.configuration.get(field).and_then(Value::as_str) else {
            return;
        };
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        let mut record = serde_json::to_vec(value).unwrap();
        record.push(b'\n');
        file.write_all(&record).unwrap();
    }

    async fn callback(&self, parent: u64, method: &str, params: Value) -> CallbackResult {
        self.callback_payload(parent, method, params, vec![]).await
    }

    async fn send_callback(
        &self,
        parent: u64,
        method: &str,
        params: Value,
        payload: Vec<u8>,
    ) -> (u64, oneshot::Receiver<CallbackResult>) {
        let (response, received) = oneshot::channel();
        let mut callbacks = self.callbacks.lock().await;
        let id = self.next_callback.fetch_add(2, Ordering::Relaxed);
        callbacks.insert(
            id,
            PendingCallback {
                parent,
                response: Some(response),
            },
        );
        self.send(
            Message::Callback {
                id,
                parent_id: parent,
                method: method.into(),
                params,
            },
            payload,
        )
        .await;
        (id, received)
    }

    async fn callback_payload(
        &self,
        parent: u64,
        method: &str,
        params: Value,
        payload: Vec<u8>,
    ) -> CallbackResult {
        let (id, received) = self.send_callback(parent, method, params, payload).await;
        let result = received.await.unwrap();
        self.send(
            Message::CallbackConsumed {
                id,
                parent_id: parent,
            },
            vec![],
        )
        .await;
        result
    }

    async fn run_nested_model_fixture(
        &self,
        parent: u64,
        fixture_field: &str,
        marker_field: &str,
    ) -> Result<(), PluginFault> {
        let Some(fixture) = self.configuration.get(fixture_field) else {
            return Ok(());
        };
        for fixture in fixture
            .as_array()
            .map_or(std::slice::from_ref(fixture), Vec::as_slice)
        {
            if let Some(gate) = fixture["wait_for_file"].as_str() {
                while !std::path::Path::new(gate).exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            self.execute_nested_model_fixture(parent, fixture, marker_field)
                .await?;
        }
        Ok(())
    }

    async fn execute_nested_model_fixture(
        &self,
        parent: u64,
        fixture: &Value,
        marker_field: &str,
    ) -> Result<(), PluginFault> {
        let body = if let Some(path) = fixture["body_file"].as_str() {
            std::fs::read(path).unwrap()
        } else {
            serde_json::to_vec(&fixture["body"]).unwrap()
        };
        if fixture["stream"] == true {
            let response = self
                .callback_payload(
                    parent,
                    "host.model.execute_stream",
                    fixture["request"].clone(),
                    body,
                )
                .await;
            let (result, payload) = match response {
                Err(error) if fixture["expect_error"] == true => {
                    self.append_observation_marker(
                        marker_field,
                        &json!({"error":error.code,"http_status":error.http_status}),
                    );
                    return Ok(());
                }
                result => result?,
            };
            assert!(payload.is_empty());
            let stream: gateway_plugin_sdk::call::host::ModelStreamResult =
                serde_json::from_value(result).unwrap();
            self.append_observation_marker(
                "nested_stream_trace_marker",
                &json!({"phase":"opened","request_id":stream.request_id.as_str()}),
            );
            if let Some(maximum) = fixture["retry_small_read"].as_u64() {
                let error = self
                    .callback(
                        parent,
                        "host.model.stream_read",
                        json!({"stream":stream.stream.as_str(),"maximum_bytes":maximum}),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(error.code, ErrorCode::Capacity);
            }
            let mut event_count = 0_u64;
            loop {
                self.append_observation_marker(
                    "nested_stream_trace_marker",
                    &json!({"phase":"read_started"}),
                );
                let (result, payload) = self
                    .callback(
                        parent,
                        "host.model.stream_read",
                        json!({
                            "stream":stream.stream.as_str(),
                            "maximum_bytes":gateway_plugin_sdk::call::model::MAX_EXECUTION_PAYLOAD_BYTES,
                        }),
                    )
                    .await?;
                let result: gateway_plugin_sdk::call::host::ModelStreamReadResult =
                    serde_json::from_value(result).unwrap();
                let events = if result.end {
                    assert!(payload.is_empty());
                    gateway_plugin_sdk::call::host::ModelEventBatch { events: Vec::new() }
                } else {
                    gateway_plugin_sdk::call::host::ModelEventBatch::decode(&payload).unwrap()
                };
                assert_eq!(usize::try_from(result.events).unwrap(), events.events.len());
                event_count += u64::from(result.events);
                self.append_observation_marker(
                    "nested_stream_trace_marker",
                    &json!({
                        "phase":"read_completed",
                        "events":result.events,
                        "end":result.end,
                        "batch":serde_json::to_value(&events.events).unwrap()
                    }),
                );
                if result.end {
                    self.append_observation_marker(
                        marker_field,
                        &json!({
                            "request_id":stream.request_id.as_str(), "events":event_count,
                        }),
                    );
                    return Ok(());
                }
            }
        }
        let callback = self
            .callback_payload(
                parent,
                "host.model.execute",
                fixture["request"].clone(),
                body,
            )
            .await;
        match callback {
            Ok((result, callback_payload)) => {
                let result: gateway_plugin_sdk::call::host::ModelExecuteResult =
                    serde_json::from_value(result).unwrap();
                let events =
                    gateway_plugin_sdk::call::host::ModelEventBatch::decode(&callback_payload)
                        .unwrap();
                assert_eq!(usize::try_from(result.events).unwrap(), events.events.len());
                self.append_observation_marker(
                    marker_field,
                    &json!({"request_id":result.request_id,"events":result.events}),
                );
                Ok(())
            }
            Err(error) if fixture["expect_error"] == true => {
                self.append_observation_marker(
                    marker_field,
                    &json!({"error":error.code,"http_status":error.http_status}),
                );
                Ok(())
            }
            Err(error) => {
                self.append_observation_marker(marker_field, &json!({"error":error.code}));
                Err(error)
            }
        }
    }

    async fn send(&self, mut message: Message, payload: Vec<u8>) {
        if self.configuration["extra_result_fields"] == true
            && let Message::Result {
                result: Value::Object(result),
                ..
            } = &mut message
        {
            result.insert("plugin_extra".into(), json!(true));
        }
        self.output.send(Frame { message, payload }).await.unwrap();
    }

    async fn send_event(&self, id: u64, sequence: &mut u64, mut payload: &[u8]) {
        let credits = self.streams.lock().await.get(&id).unwrap().clone();
        while !payload.is_empty() {
            let size = credits.take_up_to(payload.len()).await;
            let (fragment, remaining) = payload.split_at(size);
            self.send(
                Message::Stream {
                    id,
                    sequence: *sequence,
                    more: !remaining.is_empty(),
                },
                fragment.to_vec(),
            )
            .await;
            *sequence += 1;
            payload = remaining;
        }
    }

    async fn respond(&self, id: u64, method: String, params: Value, payload: Vec<u8>) {
        if self.configuration["dispatch_on_method"].as_str() == Some(method.as_str()) {
            self.callback(
                id,
                "host.http.dispatch",
                json!({
                    "settings":null,"method":"GET","uri":"/derived","version":"HTTP/1.1",
                    "headers":[],"timeout_ms":1000,"body":{"kind":"empty"}
                }),
            )
            .await
            .unwrap();
        }
        if self.configuration["invalid_response_method"].as_str() == Some(method.as_str()) {
            self.append_observation_marker("invalid_response_marker", &json!({"method":method}));
            self.send(
                Message::Result {
                    id,
                    result: json!({"invalid":true}),
                },
                vec![],
            )
            .await;
            return;
        }
        if self.configuration["log_method"].as_str() == Some(method.as_str()) {
            self.log_fixture(id).await;
        }
        if method.starts_with("stream") {
            self.send(
                Message::Result {
                    id,
                    result: json!({"stream":true}),
                },
                vec![],
            )
            .await;
            let credits = self.streams.lock().await.get(&id).unwrap().clone();
            if method == "stream_event_overflow" {
                let mut sequence = 0;
                self.send_event(
                    id,
                    &mut sequence,
                    &vec![0; gateway_plugin_sdk::MAX_STREAM_EVENT_BYTES + 1],
                )
                .await;
                self.send(Message::End { id, error: None }, vec![]).await;
                return;
            }
            if method.starts_with("stream_partial") {
                const WINDOW: usize = 256 * 1024;
                assert_eq!(credits.take_up_to(WINDOW).await, WINDOW);
                self.send(
                    Message::Stream {
                        id,
                        sequence: 0,
                        more: true,
                    },
                    vec![b'x'; WINDOW],
                )
                .await;
                if method == "stream_partial_resume" {
                    // 完整窗口已被消费，此时读取 future 尚未拿到事件尾片
                    assert_eq!(credits.take_up_to(1).await, 1);
                    self.callback(id, "test.stream_ready", json!({}))
                        .await
                        .unwrap();
                    self.send(
                        Message::Stream {
                            id,
                            sequence: 1,
                            more: false,
                        },
                        vec![b'y'],
                    )
                    .await;
                }
                let error = (method == "stream_partial_error").then(|| {
                    PluginFault::new(ErrorCode::Timeout, "stream timed out between fragments")
                });
                self.send(Message::End { id, error }, vec![]).await;
                return;
            }
            let chunks = if method.starts_with("stream_single") {
                self.callback(id, "test.stream_ready", json!({}))
                    .await
                    .unwrap();
                1
            } else {
                128
            };
            for sequence in 0..chunks {
                assert_eq!(credits.take_up_to(8192).await, 8192);
                let payload = if method == "stream_overflow" {
                    vec![b'x'; 256 * 1024 + 1]
                } else {
                    vec![sequence as u8; 8192]
                };
                let sequence = sequence + u64::from(method == "stream_sequence");
                self.send(
                    Message::Stream {
                        id,
                        sequence,
                        more: false,
                    },
                    payload,
                )
                .await;
            }
            if method == "stream_single_crash" {
                std::process::exit(7);
            }
            self.send(Message::End { id, error: None }, vec![]).await;
            return;
        }
        if self.configuration["http_probe_methods"]
            .as_array()
            .is_some_and(|methods| {
                methods
                    .iter()
                    .any(|probe| probe.as_str() == Some(method.as_str()))
            })
        {
            let body = vec![
                b'x';
                self.configuration["http_probe_body_bytes"]
                    .as_u64()
                    .unwrap() as usize
            ];
            let response = self
                .callback_payload(
                    id,
                    "host.http.do",
                    json!({"method":"POST", "url":self.configuration["http_probe_url"]}),
                    body,
                )
                .await;
            let status = match response {
                Ok((result, _)) => result["status"].as_u64().unwrap(),
                Err(error) => u64::from(error.http_status.unwrap()),
            };
            self.append_observation_marker(
                "http_probe_marker",
                &json!({"method":method,"status":status}),
            );
        }
        match method.as_str() {
            provider::REGISTER_METHOD | "upstream_adapter.register" => {
                let registration = if method == provider::REGISTER_METHOD {
                    self.append_observation_marker(
                        "provider_registration_marker",
                        &json!({"method":method}),
                    );
                    "provider_registration"
                } else {
                    "upstream_registration"
                };
                self.send(
                    Message::Result {
                        id,
                        result: json!({}),
                    },
                    serde_json::to_vec(&self.configuration[registration]).unwrap(),
                )
                .await;
                return;
            }
            provider::EXECUTE_METHOD | provider::SERVE_METHOD => {
                let result = if method == provider::SERVE_METHOD {
                    self.serve_endpoint(id, &payload).await
                } else {
                    self.execute_provider(id, &payload).await
                };
                if let Err(error) = result {
                    self.send(
                        Message::End {
                            id,
                            error: Some(error),
                        },
                        vec![],
                    )
                    .await;
                }
                return;
            }
            "upstream_adapter.execute" => {
                if let Err(error) = self.upstream_adapter(id, payload).await {
                    self.send(Message::Error { id, error }, vec![]).await;
                }
                return;
            }
            "plugin.reconcile" => {
                let result =
                    if let Some(path) = self.configuration["maintenance_wait_marker"].as_str() {
                        self.append_observation_marker(
                            "maintenance_marker",
                            &json!({"phase":"start", "id":id}),
                        );
                        while !std::path::Path::new(path).exists() {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        self.append_observation_marker(
                            "maintenance_marker",
                            &json!({"phase":"done", "id":id}),
                        );
                        Ok(())
                    } else if let Some(results) = self.data_queries(id).await {
                        self.append_observation_marker(
                            "maintenance_marker",
                            &json!({"phase":"done", "results":results}),
                        );
                        Ok(())
                    } else {
                        self.reconcile_fixture(id).await
                    };
                match result {
                    Ok(()) => {
                        self.send(
                            Message::Result {
                                id,
                                result: json!({}),
                            },
                            vec![],
                        )
                        .await
                    }
                    Err(error) => self.send(Message::Error { id, error }, vec![]).await,
                }
                return;
            }

            "policy.retry_decision" => {
                self.append_observation_marker("retry_marker", &params);
                if let Some(url) = self.configuration["retry_http_url"].as_str() {
                    let callback =
                        self.callback(id, "host.http.do", json!({"method":"POST", "url":url}));
                    if let Some(marker) = self.configuration["retry_http_return_marker"].as_str() {
                        tokio::select! {
                            _ = callback => {},
                            () = async {
                                while !std::path::Path::new(marker).exists() {
                                    tokio::time::sleep(Duration::from_millis(1)).await;
                                }
                            } => {},
                        }
                    } else {
                        let _ = callback.await;
                    }
                }
                if let Some(request) = self
                    .configuration
                    .get("retry_service_request")
                    .filter(|value| !value.is_null())
                {
                    let result = match self
                        .callback(
                            id,
                            gateway_plugin_sdk::call::services::CALL_METHOD,
                            request.clone(),
                        )
                        .await
                    {
                        Ok((result, _)) => result,
                        Err(error) => json!({"callback_error":error.code}),
                    };
                    self.append_observation_marker("retry_service_marker", &result);
                }
                if self.configuration["retry_fault"] == true {
                    self.send(
                        Message::Error {
                            id,
                            error: PluginFault::new(ErrorCode::Fault, "fixture retry failure"),
                        },
                        vec![],
                    )
                    .await;
                    return;
                }
                if let Some(delay) = self.configuration["retry_delay_ms"].as_u64() {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                let result = self
                    .configuration
                    .get("retry_decision")
                    .cloned()
                    .unwrap_or_else(|| json!({"decision":"delegate"}));
                self.send(Message::Result { id, result }, vec![]).await;
                return;
            }
            "frontend_auth.identifier" => {
                self.send(
                    Message::Result {
                        id,
                        result: serde_json::to_value(
                            gateway_plugin_sdk::call::frontend_authentication::FrontendAuthenticationIdentifier {
                                identifier: self
                                    .configuration
                                    .get("frontend_authentication_identifier")
                                    .and_then(Value::as_str)
                                    .unwrap_or("fixture-auth")
                                    .to_owned(),
                            },
                        )
                        .unwrap(),
                    },
                    vec![],
                )
                .await;
                return;
            }
            "frontend_auth.authenticate" => {
                assert_eq!(params, json!({}));
                let input: gateway_plugin_sdk::call::frontend_authentication::FrontendAuthenticationRequest =
                    serde_json::from_slice(&payload).unwrap();
                if let Some(expected) = self
                    .configuration
                    .get("expected_frontend_authorization")
                    .and_then(Value::as_str)
                {
                    assert_eq!(input.authorization, expected);
                }
                self.append_observation_marker(
                    "frontend_authentication_marker",
                    &json!({"called":true}),
                );
                let result = self
                    .configuration
                    .get("frontend_authentication_result")
                    .cloned()
                    .unwrap_or_else(|| json!({"outcome":"not_matched"}));
                self.send(
                    Message::Result {
                        id,
                        result: json!({}),
                    },
                    serde_json::to_vec(&result).unwrap(),
                )
                .await;
                return;
            }
            "model_catalog.register" => {
                self.send(
                    Message::Result {
                        id,
                        result: json!({}),
                    },
                    serde_json::to_vec(&self.configuration["model_catalog"]).unwrap(),
                )
                .await;
                return;
            }
            "management.register" => {
                self.send(
                    Message::Result {
                        id,
                        result: json!({}),
                    },
                    serde_json::to_vec(&self.configuration["management_registration"]).unwrap(),
                )
                .await;
                return;
            }
            "management.handle" => {
                let request: gateway_plugin_sdk::call::management::ManagementRequest =
                    serde_json::from_value(params).unwrap();
                self.append_observation_marker(
                    "management_marker",
                    &json!({"method":request.method,"path":request.path,"bytes":payload.len()}),
                );
                if let Some(results) = self.data_queries(id).await {
                    self.send(
                        Message::Result {
                            id,
                            result: json!({"status":200,"content_type":"application/json"}),
                        },
                        serde_json::to_vec(&results).unwrap(),
                    )
                    .await;
                    return;
                }
                if let Err(error) = self
                    .run_nested_model_fixture(
                        id,
                        "management_nested_model_fixture",
                        "management_nested_model_marker",
                    )
                    .await
                {
                    self.send(Message::Error { id, error }, vec![]).await;
                    return;
                }
                let mut response = self
                    .configuration
                    .get("management_response")
                    .cloned()
                    .unwrap_or_else(
                        || json!({"status":200,"content_type":"application/octet-stream"}),
                    );
                if self.configuration["management_echo_headers"] == true {
                    response["headers"] = serde_json::to_value(request.headers).unwrap();
                }
                self.send(
                    Message::Result {
                        id,
                        result: response,
                    },
                    payload,
                )
                .await;
                return;
            }
            "management.callback" => {
                let request: gateway_plugin_sdk::call::management::ManagementRequest =
                    serde_json::from_value(params).unwrap();
                self.send(
                    Message::Result {
                        id,
                        result: json!({"status":200,"content_type":"text/plain","headers":request.headers}),
                    },
                    b"callback received".to_vec(),
                )
                .await;
                return;
            }
            "command_line.register" => {
                self.send(
                    Message::Result {
                        id,
                        result: json!({}),
                    },
                    serde_json::to_vec(&self.configuration["command_registration"]).unwrap(),
                )
                .await;
                return;
            }
            "command_line.execute" => {
                let invocation: gateway_plugin_sdk::call::management::CommandInvocation =
                    serde_json::from_slice(&payload).unwrap();
                self.append_observation_marker(
                    "command_marker",
                    &json!({"name":invocation.name,"pid":std::process::id()}),
                );
                if self.configuration["command_crash"] == true {
                    std::process::exit(29);
                }
                if self.configuration["command_wait"] == true {
                    std::future::pending::<()>().await;
                }
                if let Err(error) = self
                    .run_nested_model_fixture(
                        id,
                        "command_nested_model_fixture",
                        "command_nested_model_marker",
                    )
                    .await
                {
                    self.send(Message::Error { id, error }, vec![]).await;
                    return;
                }
                if self.configuration["command_error_after_nested_model"].as_str()
                    == Some(invocation.name.as_str())
                {
                    self.send(
                        Message::Error {
                            id,
                            error: PluginFault::new(
                                ErrorCode::Fault,
                                "synthetic failure after nested model",
                            ),
                        },
                        vec![],
                    )
                    .await;
                    return;
                }
                let result = if let Some(request) =
                    self.configuration.get("command_service_request")
                {
                    let (result, payload) = self
                        .callback(
                            id,
                            gateway_plugin_sdk::call::services::CALL_METHOD,
                            request.clone(),
                        )
                        .await
                        .unwrap();
                    assert!(payload.is_empty());
                    json!({"stdout":serde_json::to_string(&result).unwrap(),"stderr":"","exit_code":0})
                } else if let Some(results) = self.data_queries(id).await {
                    json!({"stdout":serde_json::to_string(&results).unwrap(),"stderr":"","exit_code":0})
                } else if self.configuration["command_echo"] == true {
                    json!({"stdout":serde_json::to_string(&invocation).unwrap(),"stderr":"typed command\n","exit_code":0})
                } else {
                    self.configuration["command_result"].clone()
                };
                self.send(
                    Message::Result {
                        id,
                        result: json!({}),
                    },
                    serde_json::to_vec(&result).unwrap(),
                )
                .await;
                return;
            }
            "policy.route_model" => {
                let request: gateway_plugin_sdk::call::policy::ModelRouteRequest =
                    serde_json::from_value(params).unwrap();
                self.append_observation_marker(
                    "route_marker",
                    &json!({
                        "request": request,
                        "body": String::from_utf8_lossy(&payload),
                    }),
                );
                if let Some(fixture) = self.configuration.get("affinity_fixture") {
                    let callback = self
                        .callback(id, "host.affinity.lookup", fixture["request"].clone())
                        .await;
                    match callback {
                        Ok((result, callback_payload)) if callback_payload.is_empty() => {
                            self.append_observation_marker(
                                "affinity_marker",
                                &json!({"result":result}),
                            );
                        }
                        Ok(_) => panic!("affinity callback returned an unexpected payload"),
                        Err(error) => {
                            self.send(Message::Error { id, error }, vec![]).await;
                            return;
                        }
                    }
                }
                if let Some(fixture) = self.configuration.get("nested_model_fixture") {
                    let callback = self
                        .callback_payload(
                            id,
                            "host.model.execute",
                            fixture["request"].clone(),
                            serde_json::to_vec(&fixture["body"]).unwrap(),
                        )
                        .await;
                    match callback {
                        Ok((result, callback_payload)) => {
                            let result: gateway_plugin_sdk::call::host::ModelExecuteResult =
                                serde_json::from_value(result).unwrap();
                            let events = gateway_plugin_sdk::call::host::ModelEventBatch::decode(
                                &callback_payload,
                            )
                            .unwrap();
                            assert_eq!(
                                usize::try_from(result.events).unwrap(),
                                events.events.len()
                            );
                            self.append_observation_marker(
                                "nested_model_marker",
                                &json!({
                                    "request_id":result.request_id,
                                    "events":result.events,
                                }),
                            );
                        }
                        Err(error) if fixture["expect_error"] == true => {
                            self.append_observation_marker(
                                "nested_model_marker",
                                &json!({"error":error.code}),
                            );
                        }
                        Err(error) => {
                            self.append_observation_marker(
                                "nested_model_marker",
                                &json!({"error":error.code}),
                            );
                            self.send(Message::Error { id, error }, vec![]).await;
                            return;
                        }
                    }
                }
                if let Some(delay) = self.configuration["route_delay_ms"].as_u64() {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                if let Some(url) = self.configuration["route_http_url"].as_str() {
                    self.callback(id, "host.http.do", json!({"method":"GET", "url":url}))
                        .await
                        .unwrap();
                }
                if self.configuration["route_fault"] == true {
                    self.send(
                        Message::Error {
                            id,
                            error: PluginFault::new(ErrorCode::Fault, "fixture route failure"),
                        },
                        vec![],
                    )
                    .await;
                    return;
                }
                let result = self
                    .configuration
                    .get("route_decision")
                    .cloned()
                    .unwrap_or_else(|| json!({"decision":"unhandled"}));
                let payload = self.configuration["route_reply_payload"]
                    .as_bool()
                    .unwrap_or(false)
                    .then_some(vec![1])
                    .unwrap_or_default();
                self.send(Message::Result { id, result }, payload).await;
                return;
            }
            "policy.schedule_account" => {
                let request: gateway_plugin_sdk::call::policy::AccountScheduleRequest =
                    serde_json::from_value(params).unwrap();
                self.append_observation_marker("schedule_marker", &json!({"request":request}));
                if let Some(delay) = self.configuration["schedule_delay_ms"].as_u64() {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                if self.configuration["schedule_fault"] == true {
                    self.send(
                        Message::Error {
                            id,
                            error: PluginFault::new(ErrorCode::Fault, "fixture schedule failure"),
                        },
                        vec![],
                    )
                    .await;
                    return;
                }
                let result = self
                    .configuration
                    .get("schedule_pick_index")
                    .and_then(Value::as_u64)
                    .and_then(|index| request.candidates.get(index as usize))
                    .map_or_else(
                        || {
                            if self.configuration["schedule_by_signals"] == true {
                                return schedule_by_signals(&request);
                            }
                            self.configuration
                                .get("schedule_decision")
                                .cloned()
                                .unwrap_or_else(|| json!({"decision":"delegate","rules":[]}))
                        },
                        |candidate| json!({"decision":"pick","account_id":candidate.account_id}),
                    );
                let payload = self.configuration["schedule_reply_payload"]
                    .as_bool()
                    .unwrap_or(false)
                    .then_some(vec![1])
                    .unwrap_or_default();
                self.send(Message::Result { id, result }, payload).await;
                return;
            }
            "middleware.handle" => {
                match self.configuration["middleware_runtime_failure"].as_str() {
                    Some("crash") => std::process::exit(23),
                    Some("invalid_head") => {
                        self.send(
                            Message::Result {
                                id,
                                result: json!({"invalid":"sensitive fixture content"}),
                            },
                            vec![],
                        )
                        .await;
                        return;
                    }
                    _ => {}
                }
                use gateway_plugin_sdk::call::middleware::{
                    BODY_READ_METHOD, MiddlewareBodyRead, MiddlewareBodyReadResult,
                    MiddlewareNextRequest, MiddlewareNextResponse, MiddlewareRequestBody,
                    MiddlewareRequestHead, MiddlewareResponseBody, MiddlewareResponseHead,
                    NEXT_METHOD,
                };

                let request: MiddlewareRequestHead = serde_json::from_value(params).unwrap();
                self.append_observation_marker(
                    "middleware_marker",
                    &json!({
                        "request_id":request.request_id,
                        "mount":request.mount,
                        "protocol":request.protocol,
                        "headers":request.headers,
                        "body":String::from_utf8_lossy(&payload),
                    }),
                );
                if let Some(request) = self.configuration.get("middleware_service_request") {
                    let (result, _) = self
                        .callback(
                            id,
                            gateway_plugin_sdk::call::services::CALL_METHOD,
                            request.clone(),
                        )
                        .await
                        .unwrap();
                    assert!(result.get("Ok").is_some(), "middleware service failed");
                }
                if let Some(url) = self.configuration["middleware_http_url"].as_str() {
                    self.callback(id, "host.http.do", json!({"method":"GET", "url":url}))
                        .await
                        .unwrap();
                }
                if self.configuration["middleware_fault_before_next"] == true {
                    self.send(
                        Message::Error {
                            id,
                            error: PluginFault::new(ErrorCode::Fault, "fixture middleware failure"),
                        },
                        vec![],
                    )
                    .await;
                    return;
                }
                let (result, callback_payload) = self
                    .callback_payload(
                        id,
                        NEXT_METHOD,
                        serde_json::to_value(MiddlewareNextRequest {
                            settings: None,
                            protocol: None,
                            header_mutations: Vec::new(),
                            body: MiddlewareRequestBody::Preserve,
                            capabilities: None,
                        })
                        .unwrap(),
                        vec![],
                    )
                    .await
                    .unwrap();
                assert!(callback_payload.is_empty());
                let downstream: MiddlewareNextResponse = serde_json::from_value(result).unwrap();
                if self.configuration["middleware_map_body"] == true {
                    let body = downstream.body.clone().unwrap();
                    if self.configuration["middleware_retry_small_read"] == true {
                        let error = self
                            .callback(
                                id,
                                BODY_READ_METHOD,
                                json!({"handle":body.handle, "maximum_bytes":1}),
                            )
                            .await
                            .unwrap_err();
                        assert_eq!(error.code, ErrorCode::Capacity);
                    }
                    let (result, mut source) = self
                        .callback_payload(
                            id,
                            BODY_READ_METHOD,
                            serde_json::to_value(MiddlewareBodyRead {
                                handle: body.handle,
                                maximum_bytes: 64 * 1024,
                            })
                            .unwrap(),
                            vec![],
                        )
                        .await
                        .unwrap();
                    let read: MiddlewareBodyReadResult = serde_json::from_value(result).unwrap();
                    assert!(!read.eof && read.source_id != 0);
                    if let Some(body) = self.configuration["middleware_mapped_body"].as_str() {
                        source = body.as_bytes().to_vec();
                    } else {
                        source.push(b' ');
                    }
                    let response = MiddlewareResponseHead {
                        response: Some(downstream.response),
                        protocol: None,
                        status: None,
                        header_mutations: Vec::new(),
                        body: MiddlewareResponseBody::Stream {
                            framing: read.framing,
                        },
                    };
                    self.send(
                        Message::Result {
                            id,
                            result: serde_json::to_value(response).unwrap(),
                        },
                        vec![],
                    )
                    .await;
                    let mut mapped = Vec::with_capacity(14 + source.len());
                    mapped.extend_from_slice(b"GMB1");
                    mapped.push(1); // Only: 一个输出消费完整源 frame
                    mapped.extend_from_slice(&read.source_id.to_be_bytes());
                    mapped.push(0); // mapped frame 的 terminal 由 Runtime 从源事实恢复
                    mapped.extend_from_slice(&source);
                    let mut sequence = 0;
                    self.send_event(id, &mut sequence, &mapped).await;
                    if self.configuration["middleware_chunk_after_terminal"] == true {
                        self.send_event(id, &mut sequence, &[0]).await;
                    }
                    let error = self.configuration["middleware_error_after_terminal"]
                        .as_bool()
                        .unwrap_or(false)
                        .then(|| {
                            PluginFault::new(
                                ErrorCode::Upstream,
                                "fixture middleware stream interrupted after terminal frame",
                            )
                        });
                    self.send(Message::End { id, error }, vec![]).await;
                    return;
                }
                let response = MiddlewareResponseHead {
                    response: Some(downstream.response),
                    protocol: None,
                    status: None,
                    header_mutations: Vec::new(),
                    body: MiddlewareResponseBody::PassThrough {
                        body: downstream.body.unwrap(),
                    },
                };
                self.send(
                    Message::Result {
                        id,
                        result: serde_json::to_value(response).unwrap(),
                    },
                    vec![],
                )
                .await;
                self.send(Message::End { id, error: None }, vec![]).await;
                return;
            }
            "observer.observe" => match serde_json::from_value::<
                gateway_plugin_sdk::call::observation::Event,
            >(params)
            .unwrap()
            {
                gateway_plugin_sdk::call::observation::Event::WebSocketResponse(observation) => {
                    let payload_text = (payload.len() <= 4096)
                        .then(|| std::str::from_utf8(&payload).ok())
                        .flatten();
                    let marked = json!({
                        "label": self.configuration.get("observation_label"),
                        "observation": observation,
                        "payload_bytes": payload.len(),
                        "payload_text": payload_text,
                    });
                    self.append_observation_marker("websocket_observation_started_marker", &marked);
                    if let Some(delay) = self
                        .configuration
                        .get("websocket_observation_delay_ms")
                        .and_then(Value::as_u64)
                    {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    self.append_observation_marker("websocket_observation_marker", &marked);
                    if self.configuration.get("websocket_observation_fault")
                        == Some(&Value::Bool(true))
                    {
                        self.send(
                            Message::Error {
                                id,
                                error: PluginFault::new(
                                    ErrorCode::Fault,
                                    "fixture WebSocket observation failure",
                                ),
                            },
                            vec![],
                        )
                        .await;
                        return;
                    }
                    self.send(
                        Message::Result {
                            id,
                            result: Value::Null,
                        },
                        vec![],
                    )
                    .await;
                    return;
                }
                gateway_plugin_sdk::call::observation::Event::RequestCompleted(observation) => {
                    let marked = json!({
                        "label": self.configuration.get("observation_label"),
                        "observation": observation,
                    });
                    self.append_observation_marker("observation_started_marker", &marked);
                    if let Some(fixture) = self.configuration.get("state_fixture") {
                        let namespace = fixture["namespace"].as_str().unwrap();
                        let key = fixture["key"].as_str().unwrap();
                        let value = fixture["value"].clone();
                        let put = gateway_plugin_sdk::call::host::StatePutRequest {
                            namespace: namespace.into(),
                            key: key.into(),
                            value: value.clone(),
                            expected_version: None,
                        };
                        let put = match self
                            .callback(id, "host.state.put", serde_json::to_value(put).unwrap())
                            .await
                        {
                            Ok((result, payload)) if payload.is_empty() => {
                                serde_json::from_value::<
                                    gateway_plugin_sdk::call::host::StatePutResult,
                                >(result)
                                .unwrap()
                            }
                            Ok(_) => panic!("state put returned an unexpected payload"),
                            Err(error) => {
                                self.send(Message::Error { id, error }, vec![]).await;
                                return;
                            }
                        };
                        let get = gateway_plugin_sdk::call::host::StateGetRequest {
                            namespace: namespace.into(),
                            key: key.into(),
                        };
                        let get = match self
                            .callback(id, "host.state.get", serde_json::to_value(get).unwrap())
                            .await
                        {
                            Ok((result, payload)) if payload.is_empty() => {
                                serde_json::from_value::<
                                    gateway_plugin_sdk::call::host::StateGetResult,
                                >(result)
                                .unwrap()
                            }
                            Ok(_) => panic!("state get returned an unexpected payload"),
                            Err(error) => {
                                self.send(Message::Error { id, error }, vec![]).await;
                                return;
                            }
                        };
                        let record = get.record.unwrap();
                        assert_eq!(record.value, value);
                        assert_eq!(record.version, put.version);
                        if let Some(denied_namespace) =
                            fixture.get("denied_namespace").and_then(Value::as_str)
                        {
                            let denied = self
                                .callback(
                                    id,
                                    "host.state.get",
                                    serde_json::to_value(
                                        gateway_plugin_sdk::call::host::StateGetRequest {
                                            namespace: denied_namespace.into(),
                                            key: key.into(),
                                        },
                                    )
                                    .unwrap(),
                                )
                                .await;
                            assert!(matches!(
                                denied,
                                Err(error) if error.code == ErrorCode::PermissionDenied
                            ));
                        }
                        let deleted = match self
                            .callback(
                                id,
                                "host.state.delete",
                                serde_json::to_value(
                                    gateway_plugin_sdk::call::host::StateDeleteRequest {
                                        namespace: namespace.into(),
                                        key: key.into(),
                                        expected_version: put.version,
                                    },
                                )
                                .unwrap(),
                            )
                            .await
                        {
                            Ok((result, payload)) if payload.is_empty() => {
                                serde_json::from_value::<
                                    gateway_plugin_sdk::call::host::StateDeleteResult,
                                >(result)
                                .unwrap()
                            }
                            Ok(_) => panic!("state delete returned an unexpected payload"),
                            Err(error) => {
                                self.send(Message::Error { id, error }, vec![]).await;
                                return;
                            }
                        };
                        assert!(deleted.deleted);
                        self.append_observation_marker(
                        "state_marker",
                        &json!({"version": put.version, "schema_version": record.schema_version}),
                    );
                    }
                    if let Some(delay) = self
                        .configuration
                        .get("observation_delay_ms")
                        .and_then(Value::as_u64)
                    {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    self.append_observation_marker("observation_marker", &marked);
                    if self.configuration.get("observation_fault") == Some(&Value::Bool(true)) {
                        self.send(
                            Message::Error {
                                id,
                                error: PluginFault::new(
                                    ErrorCode::Fault,
                                    "fixture observation failure",
                                ),
                            },
                            vec![],
                        )
                        .await;
                        return;
                    }
                    self.send(
                        Message::Result {
                            id,
                            result: Value::Null,
                        },
                        vec![],
                    )
                    .await;
                    return;
                }
            },
            "slow" => tokio::time::sleep(Duration::from_millis(400)).await,
            "hang" | "hang_uncancellable" => return,
            "crash" => std::process::exit(7),
            "callback" | "callback_method" => {
                let callback_method = if method == "callback_method" {
                    params["method"].as_str().unwrap().to_owned()
                } else {
                    "host.log".into()
                };
                let (callback, received) = self
                    .send_callback(id, &callback_method, params, payload)
                    .await;
                self.send(Message::Suspend { id, epoch: 1 }, vec![]).await;
                let result = received.await.unwrap();
                let (resumed, granted) = oneshot::channel();
                self.resumptions.lock().await.insert(id, resumed);
                self.send(Message::Resume { id, epoch: 1 }, vec![]).await;
                granted.await.unwrap();
                self.send(
                    Message::CallbackConsumed {
                        id: callback,
                        parent_id: id,
                    },
                    vec![],
                )
                .await;
                match result {
                    Ok((result, payload)) => {
                        self.send(Message::Result { id, result }, payload).await
                    }
                    Err(error) => self.send(Message::Error { id, error }, vec![]).await,
                }
                return;
            }
            "forged_callback" => {
                self.send(
                    Message::Callback {
                        id: self.next_callback.fetch_add(2, Ordering::Relaxed),
                        parent_id: 999999,
                        method: "host.log".into(),
                        params,
                    },
                    payload,
                )
                .await;
                return;
            }
            "deny" => {
                let mut error = PluginFault::new(ErrorCode::Rejected, "policy denied");
                error.http_status = Some(403);
                self.send(Message::Error { id, error }, vec![]).await;
                return;
            }
            "plugin.register" => {
                self.append_observation_marker("registration_started_marker", &json!({"id":id}));
                if let Some(delay) = self.configuration["registration_delay_ms"].as_u64() {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                if let Some(request) = self.configuration.get("registration_http") {
                    let result = self
                        .callback_payload(
                            id,
                            "host.http.do",
                            request["params"].clone(),
                            request["body"].as_str().unwrap().as_bytes().to_vec(),
                        )
                        .await;
                    if let Err(error) = result {
                        self.send(Message::Error { id, error }, vec![]).await;
                        return;
                    }
                }
                if self.configuration["exit_during_registration"] == true {
                    std::process::exit(31);
                }
                self.send(
                    Message::Result {
                        id,
                        result: serde_json::to_value(&self.registration).unwrap(),
                    },
                    vec![],
                )
                .await;
                return;
            }
            _ => {}
        }
        self.send(Message::Result { id, result: params }, payload)
            .await;
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let mut input = tokio::io::stdin();
    let (output, mut frames) = mpsc::channel::<Frame>(64);
    tokio::spawn(async move {
        let mut output = tokio::io::stdout();
        while let Some(frame) = frames.recv().await {
            write_frame(&mut output, &frame).await.unwrap();
        }
    });
    let hello = read_frame(&mut input).await.unwrap();
    if matches!(&hello.message, Message::Hello { handshake } if handshake.configuration["sdk_session"] == true)
    {
        scheduled::run(hello, input).await;
        return;
    }
    let Message::Hello { mut handshake } = hello.message else {
        panic!("expected handshake")
    };
    if let Some(events) = handshake
        .configuration
        .get("execution_events_by_artifact")
        .and_then(Value::as_object)
        .and_then(|events| events.get(&handshake.artifact_sha256))
        .cloned()
    {
        handshake.configuration["execution_events"] = events;
    }
    let startup = record_startup(&handshake.configuration);
    if let Some(gate) = handshake.configuration["startup_gate"].as_str() {
        while !std::path::Path::new(gate).exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    if handshake
        .configuration
        .get("startup")
        .and_then(Value::as_str)
        == Some("fail")
        || handshake.configuration["startup_failures"]
            .as_array()
            .and_then(|failures| failures.get(startup))
            .and_then(Value::as_bool)
            == Some(true)
    {
        if let Some(delay) = handshake.configuration["startup_fail_delay_ms"].as_u64() {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        std::process::exit(9)
    }
    if let Some(delay) = handshake
        .configuration
        .get("startup_delay_ms")
        .and_then(Value::as_u64)
    {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let mut contributes = handshake.contributes.clone();
    if handshake.configuration["registration_mismatch"] == true
        && let Some(declaration) = contributes.values_mut().next()
    {
        declaration.id.push_str(".unexpected");
    }
    let registration = gateway_plugin_sdk::call::registration::Registration { contributes };
    let peer = Arc::new(Peer {
        registration,
        configuration: handshake.configuration,
        output,
        callbacks: Mutex::new(BTreeMap::new()),
        next_callback: AtomicU64::new(2),
        resumptions: Mutex::new(BTreeMap::new()),
        streams: Mutex::new(BTreeMap::new()),
    });
    let exit_after_ready_signal = peer.configuration["exit_after_ready_signals"]
        .as_array()
        .and_then(|signals| signals.get(startup))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    peer.send(
        Message::Ready {
            protocol_version: gateway_plugin_sdk::PROTOCOL_VERSION,
            incarnation: handshake.incarnation,
            call_budgets: serde_json::from_value(
                peer.configuration
                    .get("call_budgets_ms")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            )
            .unwrap(),
        },
        vec![],
    )
    .await;
    if let Some(signal) = exit_after_ready_signal {
        tokio::spawn(async move {
            while !std::path::Path::new(&signal).exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            std::process::exit(7);
        });
    }
    let mut tasks = BTreeMap::new();
    let mut uncancellable = std::collections::BTreeSet::new();
    let mut last_call = 0;
    let mut paused_read: Option<(String, String)> = None;
    loop {
        let frame = if let Some((entered, release)) = paused_read.take() {
            // 先确认下一帧已经开始写入，再暂停消费，稳定制造共享写泵的背压
            let prefix = input.read_u32().await.unwrap().to_be_bytes();
            std::fs::write(entered, b"reading").unwrap();
            while !std::path::Path::new(&release).exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            read_frame(&mut prefix.as_slice().chain(&mut input)).await
        } else {
            read_frame(&mut input).await
        };
        let Ok(frame) = frame else { break };
        match frame.message {
            Message::Call {
                id,
                method,
                params,
                context,
            } => {
                assert!(id > last_call && !id.is_multiple_of(2) && context.call_id == id);
                last_call = id;
                match method.as_str() {
                    provider::REGISTER_METHOD => {
                        assert_eq!(context.stage, Stage::Registration);
                        assert_eq!(params, json!({}));
                        assert!(frame.payload.is_empty());
                    }
                    provider::EXECUTE_METHOD | provider::SERVE_METHOD => {
                        assert_eq!(context.stage, Stage::Upstream);
                        assert!(context.resource_stream);
                        assert_eq!(params, json!({}));
                    }
                    _ => {}
                }
                if method == "pause_next_frame" {
                    paused_read = Some((
                        params["entered"].as_str().unwrap().to_owned(),
                        params["release"].as_str().unwrap().to_owned(),
                    ));
                    peer.send(
                        Message::Result {
                            id,
                            result: json!({}),
                        },
                        vec![],
                    )
                    .await;
                    continue;
                }
                peer.append_observation_marker(
                    "call_context_marker",
                    &json!({"method":method, "context":context}),
                );
                if matches!(
                    method.as_str(),
                    "malformed_truncated_frame"
                        | "malformed_frame_length"
                        | "malformed_metadata"
                        | "malformed_empty_stream"
                ) {
                    let (length, metadata): (u32, &[u8]) = if method == "malformed_metadata" {
                        let bytes = br#"{"type":"PRIVATE_INVALID_FRAME_KIND"}"#;
                        (bytes.len() as u32, bytes)
                    } else if method == "malformed_empty_stream" {
                        let bytes = br#"{"type":"stream","id":1,"sequence":0,"more":false}"#;
                        (bytes.len() as u32, bytes)
                    } else if method == "malformed_truncated_frame" {
                        (16, b"{")
                    } else {
                        (64 * 1024 + 1, &[])
                    };
                    let mut output = tokio::io::stdout();
                    output.write_u32(length).await.unwrap();
                    output.write_u64(0).await.unwrap();
                    output.write_all(metadata).await.unwrap();
                    output.flush().await.unwrap();
                    std::process::exit(42);
                }
                tasks.retain(|_, task: &mut tokio::task::JoinHandle<()>| !task.is_finished());
                if method == "hang_uncancellable" {
                    uncancellable.insert(id);
                }
                if method.starts_with("stream")
                    || matches!(
                        method.as_str(),
                        "middleware.handle"
                            | "upstream_adapter.execute"
                            | provider::EXECUTE_METHOD
                            | provider::SERVE_METHOD
                    )
                {
                    peer.streams
                        .lock()
                        .await
                        .insert(id, Arc::new(Credits::default()));
                }
                if method == "observer.observe" {
                    peer.append_observation_marker(
                        "request_context_marker",
                        &json!({"request":context.request.as_deref()}),
                    );
                }
                let peer = Arc::clone(&peer);
                tasks.insert(
                    id,
                    tokio::spawn(
                        async move { peer.respond(id, method, params, frame.payload).await },
                    ),
                );
            }
            Message::Resumed { id, epoch: 1 } => {
                if let Some(resumed) = peer.resumptions.lock().await.remove(&id) {
                    let _ = resumed.send(());
                }
            }
            Message::Cancel { id } => {
                if uncancellable.contains(&id) {
                    continue;
                }
                if let Some(task) = tasks.remove(&id) {
                    task.abort();
                    let _ = task.await;
                }
                peer.streams.lock().await.remove(&id);
                peer.callbacks
                    .lock()
                    .await
                    .retain(|_, callback| callback.parent != id);
                peer.append_observation_marker(
                    "execution_cancelled_marker",
                    &json!({"call_id":id}),
                );
                peer.send(Message::Cancelled { id }, vec![]).await;
            }
            Message::Credit { id, bytes, frames } => {
                if let Some(credits) = peer.streams.lock().await.get(&id) {
                    credits.grant(bytes, frames).await;
                    if peer.configuration.get("stream_credit_marker").is_some() {
                        peer.append_observation_marker("stream_credit_marker", &json!(id));
                    }
                }
            }
            Message::Result { id, result } => {
                let parent = peer.callbacks.lock().await.remove(&id);
                if let Some(callback) = parent {
                    if let Some(response) = callback.response {
                        let _ = response.send(Ok((result, frame.payload)));
                    } else {
                        peer.send(
                            Message::Result {
                                id: callback.parent,
                                result,
                            },
                            frame.payload,
                        )
                        .await;
                    }
                }
            }
            Message::Error { id, error } => {
                let parent = peer.callbacks.lock().await.remove(&id);
                if let Some(callback) = parent {
                    if let Some(response) = callback.response {
                        let _ = response.send(Err(error));
                    } else {
                        peer.send(
                            Message::Error {
                                id: callback.parent,
                                error,
                            },
                            frame.payload,
                        )
                        .await;
                    }
                }
            }
            Message::Shutdown => break,
            _ => {}
        }
    }
}

impl Peer {
    async fn execute_provider(&self, id: u64, payload: &[u8]) -> Result<(), PluginFault> {
        let (request, body) = provider::ProviderRequest::decode(payload).unwrap();
        // 标记只记录测试材料是否匹配，任何凭据正文都不落盘
        let credential_matches = request.credential.schema_version == 1
            && request.credential.material == json!({"token":"provider-test-token"});
        self.append_observation_marker(
            "upstream_marker",
            &json!({
                "provider": request.provider_id,
                "key": request.client_key_id,
                "account": request.account_id,
                "credential_revision": request.credential_revision,
                "model": request.upstream_model,
                "protocol": request.protocol,
                "operation": request.operation,
                "authentication_kind": request.authentication_kind,
                "credential_matches": credential_matches,
                "price": request.price,
            }),
        );
        if self.configuration["provider_exit_on_execute"] == true {
            std::process::exit(9);
        }
        let mut callbacks = std::borrow::Cow::Borrowed(&self.configuration["upstream_callbacks"]);
        if self.configuration["provider_sign_request"] == true {
            use base64::{Engine as _, engine::general_purpose::STANDARD};

            let token = request.credential.material["token"].as_str().unwrap();
            let (header, value) = match request.authentication_kind.as_str() {
                "bearer" => ("Authorization", STANDARD.encode(format!("Bearer {token}"))),
                "x-api-key" => ("x-api-key", STANDARD.encode(token)),
                _ => panic!("测试插件未实现该认证方式"),
            };
            callbacks.to_mut()[0]["params"]["headers"] = json!([[header, value]]);
        }
        self.upstream_response(id, &request.account_id, &request.protocol, body, &callbacks)
            .await
    }

    async fn upstream_adapter(&self, id: u64, payload: Vec<u8>) -> Result<(), PluginFault> {
        let (request, body) = UpstreamAdapterRequest::decode(&payload).unwrap();
        if let Some(expected) = self.configuration.get("expected_fast_mode") {
            assert_eq!(request.fast_mode, expected.as_str().unwrap());
        }
        // 假凭据用于检测宿主是否把已选账号令牌放入了插件输入
        assert!(!String::from_utf8_lossy(&payload).contains("fixture-native-token"));
        self.append_observation_marker("upstream_marker", &json!({"key":request.client_key_id,"account":request.account_id,"continuation":request.continuation}));
        let callbacks = request
            .continuation
            .as_ref()
            .and_then(|_| self.configuration.get("upstream_continuation_callbacks"))
            .unwrap_or(&self.configuration["upstream_callbacks"]);
        self.upstream_response(id, &request.account_id, &request.protocol, body, callbacks)
            .await
    }

    async fn upstream_response(
        &self,
        id: u64,
        account_id: &str,
        protocol: &str,
        body: Vec<u8>,
        callbacks: &Value,
    ) -> Result<(), PluginFault> {
        self.send(
            Message::Result {
                id,
                result: json!({}),
            },
            vec![],
        )
        .await;
        let mut response_body = vec![];
        for callback in callbacks.as_array().into_iter().flatten() {
            if let Some(marker) = callback["pending_marker"].as_str() {
                // 等真实服务器确认收到字节，再报告失败，避免依赖回调调度顺序
                let _pending = self
                    .send_callback(
                        id,
                        callback["method"].as_str().unwrap(),
                        callback["params"].clone(),
                        body.clone(),
                    )
                    .await;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !std::path::Path::new(marker).exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .map_err(|_| {
                    PluginFault::new(ErrorCode::Timeout, "pending HTTP fixture did not start")
                })?;
                continue;
            }
            let callbacks = callback
                .as_array()
                .map_or_else(|| std::slice::from_ref(callback), Vec::as_slice);
            let results = futures::future::try_join_all(callbacks.iter().map(|callback| {
                let payload = if callback["body"] == "request" {
                    body.clone()
                } else {
                    callback["body"]
                        .as_str()
                        .unwrap_or_default()
                        .as_bytes()
                        .to_vec()
                };
                let reply = self.callback_payload(
                    id,
                    callback["method"].as_str().unwrap(),
                    callback["params"].clone(),
                    payload,
                );
                async move {
                    if let Some(expected) = callback.get("expected_error_code") {
                        let error = reply.await.unwrap_err();
                        assert_eq!(json!(error.code), *expected);
                        Ok((Value::Null, vec![]))
                    } else if let Some(expected) = callback.get("expected_error") {
                        let error = reply.await.unwrap_err();
                        assert_eq!(
                            json!({
                                "code":error.code,
                                "send_state":error.send_state,
                                "reason":error.details.unwrap()["reason"]
                            }),
                            *expected
                        );
                        Ok((Value::Null, vec![]))
                    } else {
                        reply.await
                    }
                }
            }))
            .await?;
            for (callback, (result, payload)) in callbacks.iter().zip(results) {
                if let Some(expected) = callback["expected_payload_bytes"].as_u64() {
                    assert_eq!(payload.len(), usize::try_from(expected).unwrap());
                }
                if callback["expect_request_body"] == true {
                    assert!(payload == body);
                }
                self.append_observation_marker("upstream_http_marker", &result);
                if let Some(stream) = result["stream"].as_str() {
                    response_body.clear();
                    let read_method = if callback["method"] == "host.http.do_stream" {
                        "host.http.stream_read"
                    } else {
                        "host.upstream.http.stream_read"
                    };
                    loop {
                        let (result, chunk) = self
                            .callback_payload(
                                id,
                                read_method,
                                json!({"stream":stream,"maximum_bytes":65536}),
                                vec![],
                            )
                            .await?;
                        self.append_observation_marker("upstream_http_marker", &result);
                        response_body.extend(chunk);
                        if result["eof"] == true {
                            break;
                        }
                    }
                } else if !payload.is_empty() {
                    response_body = payload;
                }
            }
        }
        let events = self.configuration["upstream_account_events"]
            .get(account_id)
            .unwrap_or(&self.configuration["upstream_events"])
            .as_array()
            .unwrap();
        let mut sequence = 0;
        for event in events {
            let mut message = UpstreamAdapterEvent::new(
                serde_json::from_value::<ExecutionEvent>(event["event"].clone()).unwrap(),
            );
            message.observation = event
                .get("observation")
                .map(|value| serde_json::from_value(value.clone()).unwrap());
            message.continuation = event
                .get("continuation")
                .map(|value| serde_json::from_value(value.clone()).unwrap());
            message.failure = event
                .get("failure")
                .map(|value| serde_json::from_value(value.clone()).unwrap());
            message.cost_usd = event["cost_usd"].as_str().map(str::to_owned);
            if let Some(data) = event.get("provider_data") {
                message = message.with_provider_data(data.clone()).unwrap();
            }
            if event["wire"] == "http" {
                message.event.wire = Some(WireEvent {
                    protocol: protocol.to_owned(),
                    payload: WirePayload::RawJson {
                        body: response_body.clone(),
                    },
                });
            } else if event["wire"] == "sse" {
                message.event.wire = Some(WireEvent {
                    protocol: protocol.to_owned(),
                    payload: WirePayload::RawSse {
                        frame: response_body.clone(),
                    },
                });
            }
            let payload = message.encode().unwrap();
            self.send_event(id, &mut sequence, &payload).await;
        }
        if let Some(signal) = self.configuration["provider_exit_after_events"].as_str() {
            // 等宿主实际消费部分响应，避免退出时尚有事件滞留在进程的写队列
            while !std::path::Path::new(signal).exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            std::process::exit(9);
        }
        let error = (self.configuration["upstream_tail_error"] == true)
            .then(|| PluginFault::new(ErrorCode::Fault, "fixture terminal fault"));
        self.send(Message::End { id, error }, vec![]).await;
        Ok(())
    }
}
