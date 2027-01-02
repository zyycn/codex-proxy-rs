//! 验证代理管理 HTTP 接口的位置字段、部分更新与账号操作

use std::sync::Mutex;

use async_trait::async_trait;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::Utc;
use gateway_admin::{
    model::{BatchResult, MutationContext, Revision, proxies::*},
    ports::{
        proxy::{ProbeRoute, ProxyProbe, ProxyStore},
        store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult, DeleteResults},
    },
};
use gateway_core::account::ProviderAccountId;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::{AdminTestFixture, AdminTestState};

#[tokio::test]
async fn proxy_location_round_trips_preserves_omitted_and_clears_null() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let location =
        json!({"country":"JP", "region":"Tokyo", "city":"Tokyo", "timezone":"Asia/Tokyo"});
    let (status, created) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([{
            "name":"Tokyo", "proxyUrl":"http://proxy.example:8080", "location":location
        }])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["items"][0]["data"]["record"]["location"], location);
    let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
    assert_eq!(listed["items"][0]["location"], location);
    for (revision, change, expected) in [
        (1, None, location.clone()),
        (2, Some(Value::Null), Value::Null),
        (3, Some(location.clone()), location.clone()),
    ] {
        let mut body = json!({"id":"proxy_test", "revision":revision, "name":"Renamed"});
        if let Some(change) = change {
            body["location"] = change;
        }
        let (status, changed) =
            request(&fixture, "/api/admin/proxies/update", Some(body), true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(changed["record"]["location"], expected);
    }
}

#[tokio::test]
async fn proxy_location_rejects_invalid_and_incomplete_input() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (field, value) in [
        ("country", json!("jp")),
        ("city", json!(" ")),
        ("region", json!("Tokyo\n")),
        ("city", json!("x".repeat(129))),
        ("timezone", json!("Asia/Typo")),
    ] {
        let mut invalid =
            json!({"country":"JP", "region":"Tokyo", "city":"Tokyo", "timezone":"Asia/Tokyo"});
        invalid[field] = value;
        let (status, result) = request(&fixture, "/api/admin/proxies/create", Some(json!([{"name":"Invalid", "proxyUrl":"http://proxy.example:8080", "location":invalid}])), true).await;
        assert_eq!(status, StatusCode::OK);
        let expected = if field == "timezone" {
            "/problems/input/proxy-format-invalid"
        } else {
            "/problems/proxy/location-invalid"
        };
        assert_eq!(result["items"][0]["problem"]["status"], 422, "{field}");
        assert_eq!(result["items"][0]["problem"]["type"], expected, "{field}");
    }
    let (status, result) = request(&fixture, "/api/admin/proxies/create", Some(json!([{"name":"Incomplete", "proxyUrl":"http://proxy.example:8080", "location":{"country":"JP"}}])), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["items"][0]["problem"]["status"], 422);
    let (status, created) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([{"name":"Legacy", "proxyUrl":"http://proxy.example:8080"}])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(created["items"][0]["data"]["record"]["location"].is_null());
}

#[tokio::test]
async fn site_tests_use_saved_targets_and_preserve_the_exit_test() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let path = "/api/admin/proxies/targets";
    assert_eq!(
        request(&fixture, path, None, false).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (_, initial) = request(&fixture, path, None, true).await;
    let revision = &initial["revision"];
    let target = json!({"name":"ChatGPT","url":"https://chatgpt.com/cdn-cgi/trace"});
    for targets in [
        json!([{"name":"A","url":"http://example.org"}]),
        json!([{"name":"A","url":"https://user:pass@example.org"}]),
        json!([target, target]),
    ] {
        let (status, _) = request(
            &fixture,
            path,
            Some(json!({"revision":revision,"targets":targets})),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let settings = json!({"revision":revision,"targets":[target]});
    let (status, saved) = request(&fixture, path, Some(settings.clone()), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        request(&fixture, path, Some(settings), true).await.0,
        StatusCode::CONFLICT
    );
    let (status, _) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([{"name":"Office","proxyUrl":"http://proxy.example:8080"}])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let run_path = "/api/admin/proxies/targets/test";
    let mut run = json!({"proxyIds":["proxy_test"],"targetName":"ChatGPT","revision":revision});
    assert_eq!(
        request(&fixture, run_path, Some(run.clone()), true).await.1["items"][0]["problem"]["status"],
        409
    );
    run["revision"] = saved["revision"].clone();
    let (status, response) = request(&fixture, run_path, Some(run.clone()), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response["items"][0]["data"],
        json!({"proxyName":"Office","result":{"kind":"http","status":403,"exitIp":null,"latencyMs":18}})
    );
    let (_, page) = request(&fixture, "/api/admin/proxies", None, true).await;
    assert!(page["items"][0]["lastTest"].is_null());
    let path = run_path;
    let mut batch = json!({"targetName":"ChatGPT","revision":saved["revision"],"proxyIds":["proxy_test","missing"]});
    let (status, mixed) = request(&fixture, path, Some(batch.clone()), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mixed["items"][0], response["items"][0]);
    assert_eq!(mixed["items"][1]["problem"]["status"], 404);
    batch["revision"] = revision.clone();
    batch["proxyIds"] = json!(["proxy_test", "missing", "skipped"]);
    let (_, stale) = request(&fixture, path, Some(batch.clone()), true).await;
    assert_eq!(stale["items"][0]["problem"]["status"], 409);
    assert_eq!(stale["items"][2]["status"], "skipped");
    batch["proxyIds"] = json!(["proxy_test", "proxy_test"]);
    assert_eq!(
        request(&fixture, path, Some(batch), true).await.0,
        StatusCode::BAD_REQUEST
    );
    run["targetName"] = json!("https://another.example");
    assert_eq!(
        request(&fixture, run_path, Some(run), true).await.1["items"][0]["problem"]["status"],
        404
    );
}

#[derive(Default)]
pub(super) struct MemoryProxies(Mutex<Vec<ProxyRecord>>, Mutex<Option<ProxyTestTargets>>);

#[tokio::test]
async fn proxy_enabled_updates_preserve_connection_and_omitted_state() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let (status, created) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([{
            "name":"Office", "proxyUrl":"http://proxy.example:8080"
        }])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let created = &created["items"][0]["data"]["record"];
    assert_eq!(created["enabled"], true);
    assert_eq!(created["disabledPolicy"], "deployment_default");
    for (revision, mut body, enabled, policy) in [
        (1, json!({"enabled": false}), false, "deployment_default"),
        (
            2,
            json!({"disabledPolicy": "pause_accounts"}),
            false,
            "pause_accounts",
        ),
        (3, json!({}), false, "pause_accounts"),
        (4, json!({"enabled": true}), true, "pause_accounts"),
        (
            5,
            json!({"enabled": false, "disabledPolicy": "deployment_default"}),
            false,
            "deployment_default",
        ),
    ] {
        body["id"] = created["id"].clone();
        body["revision"] = json!(revision);
        body["name"] = created["name"].clone();
        let (status, changed) =
            request(&fixture, "/api/admin/proxies/update", Some(body), true).await;
        assert_eq!(status, StatusCode::OK);
        let record = &changed["record"];
        assert_eq!(record["enabled"], enabled);
        assert_eq!(record["disabledPolicy"], policy);
        assert_eq!(record["endpoint"], created["endpoint"]);
        let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
        assert_eq!(listed["items"][0]["enabled"], enabled);
        assert_eq!(listed["items"][0]["disabledPolicy"], policy);
    }
}

fn missing() -> AdminStoreError {
    AdminStoreError::new(AdminStoreErrorKind::NotFound, "proxy", "missing proxy")
}

#[async_trait]
impl ProxyStore for MemoryProxies {
    async fn remove_account(
        &self,
        proxy_id: &str,
        account_id: &ProviderAccountId,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        if proxy_id != "proxy_test" || account_id.as_str() != "acct_linked" {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Conflict,
                "proxy account",
                "changed binding",
            ));
        }
        Ok(Revision::new(4).unwrap())
    }

    async fn test_targets(&self) -> AdminStoreResult<ProxyTestTargets> {
        Ok(self
            .1
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| ProxyTestTargets {
                revision: Revision::new(1).unwrap(),
                targets: vec![],
            }))
    }
    async fn replace_test_targets(
        &self,
        settings: &ProxyTestTargets,
        _: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        let mut saved = self.1.lock().unwrap();
        let current = saved.as_ref().map_or(1, |value| value.revision.get());
        if current != settings.revision.get() {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::StaleRevision,
                "proxy test targets",
                "stale revision",
            ));
        }
        let revision = Revision::new(current + 1).unwrap();
        *saved = Some(ProxyTestTargets {
            revision,
            targets: settings.targets.clone(),
        });
        Ok(revision)
    }
    async fn reserve_import(
        &self,
        _: &str,
    ) -> AdminStoreResult<gateway_admin::ports::proxy::ProxyImportReservation> {
        Err(missing())
    }
    async fn list(&self, query: ProxyListQuery) -> AdminStoreResult<ProxyPage> {
        let items = self.0.lock().unwrap().clone();
        Ok(ProxyPage {
            total: u64::try_from(items.len()).unwrap(),
            items,
            page: query.page,
            page_size: query.page_size.get(),
        })
    }
    async fn get(&self, id: &str) -> AdminStoreResult<ProxyRecord> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|record| record.id == id)
            .cloned()
            .ok_or_else(missing)
    }
    async fn list_accounts(
        &self,
        query: ProxyAccountListQuery,
    ) -> AdminStoreResult<ProxyAccountPage> {
        if !self
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|record| record.id == query.proxy_id)
        {
            return Err(missing());
        }
        Ok(ProxyAccountPage {
            items: vec![ProxyAccountRef {
                platform_icon: None,
                upstream: None,
                id: "acct_linked".to_owned(),
                name: "工作账号".to_owned(),
                email: Some("work@example.invalid".to_owned()),
                provider_kind: "openai".to_owned(),
                authentication_kind: "oauth".to_owned(),
                plan_type: Some("plus".to_owned()),
                plan_type_display: None,
                groups: vec![],
                enabled: true,
            }],
            total: 21,
            page: query.page,
            page_size: query.page_size.get(),
        })
    }
    async fn create(
        &self,
        commands: Vec<NewProxy>,
        _: &MutationContext,
    ) -> AdminStoreResult<Vec<AdminStoreResult<ProxyMutation>>> {
        let mut stored = self.0.lock().unwrap();
        let config_revision = Revision::new(2).unwrap();
        Ok(commands
            .into_iter()
            .map(|command| Self::insert(&mut stored, command, config_revision))
            .collect())
    }

    async fn update(
        &self,
        command: UpdateProxy,
        _: &MutationContext,
    ) -> AdminStoreResult<ProxyMutation> {
        let mut stored = self.0.lock().unwrap();
        let record = stored
            .iter_mut()
            .find(|record| record.id == command.id)
            .ok_or_else(missing)?;
        record.name = command.name;
        if let Some(enabled) = command.enabled {
            record.enabled = enabled;
        }
        if let Some(policy) = command.disabled_policy {
            record.disabled_policy = policy;
        }
        if let Some(auto_location) = command.auto_location {
            if auto_location != record.auto_location {
                record.detected_location = None;
            }
            record.auto_location = auto_location;
        }
        if let Some(location) = command.location {
            record.location = location;
        }
        if let Some(proxy) = command.proxy {
            if record.proxy.expose_url() != proxy.expose_url() {
                record.detected_location = None;
            }
            record.proxy =
                proxy.with_max_websocket_connections(record.proxy.max_websocket_connections());
        }
        if let Some(result) = command.test {
            record.detected_location = record.detected_location_after_test(&result);
            record.last_test = Some(result);
            record.last_test_at = Some(Utc::now());
        }
        if let Some(limit) = command.max_websocket_connections {
            record.proxy = record.proxy.clone().with_max_websocket_connections(limit);
        }
        record.revision = Revision::new(record.revision.get() + 1).unwrap();
        Ok(ProxyMutation {
            config_revision: record.revision,
            record: record.clone(),
        })
    }
    async fn delete(
        &self,
        commands: Vec<DeleteProxy>,
        _: &MutationContext,
    ) -> AdminStoreResult<DeleteResults> {
        if commands
            .iter()
            .any(|command| command.id == "proxy_unavailable")
        {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Unavailable,
                "proxy",
                "private store failure",
            ));
        }
        let mut stored = self.0.lock().unwrap();
        let config_revision = Revision::new(3).unwrap();
        Ok(commands
            .into_iter()
            .map(|command| {
                if command.id == "proxy_plugin" {
                    return Err(AdminStoreError::new(
                        AdminStoreErrorKind::Conflict,
                        gateway_admin::ports::store::PLUGIN_ACCOUNT_REFERENCE,
                        "private proxy association",
                    ));
                }
                let index = stored
                    .iter()
                    .position(|record| record.id == command.id)
                    .ok_or_else(missing)?;
                if stored[index].revision != command.revision {
                    return Err(AdminStoreError::new(
                        AdminStoreErrorKind::Conflict,
                        "proxy",
                        "stale revision",
                    ));
                }
                stored.remove(index);
                Ok(config_revision)
            })
            .map(BatchResult::Completed)
            .collect())
    }
    async fn record_test(
        &self,
        id: &str,
        revision: Revision,
        result: ProxyTestResult,
        _: &MutationContext,
    ) -> AdminStoreResult<ProxyMutation> {
        let mut stored = self.0.lock().unwrap();
        let record = stored
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or_else(missing)?;
        if record.revision != revision {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Conflict,
                "proxy",
                "stale revision",
            ));
        }
        record.detected_location = record.detected_location_after_test(&result);
        record.last_test = Some(result);
        record.last_test_at = Some(Utc::now());
        if record.auto_location {
            record.revision = Revision::new(record.revision.get() + 1).unwrap();
        }
        Ok(ProxyMutation {
            config_revision: record.revision,
            record: record.clone(),
        })
    }
}

impl MemoryProxies {
    fn insert(
        stored: &mut Vec<ProxyRecord>,
        command: NewProxy,
        config_revision: Revision,
    ) -> AdminStoreResult<ProxyMutation> {
        if stored
            .iter()
            .any(|record| record.proxy.expose_url() == command.proxy.expose_url())
        {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Conflict,
                "proxy",
                "duplicate",
            ));
        }
        let mut record = ProxyRecord {
            enabled: true,
            disabled_policy: Default::default(),
            auto_location: command.auto_location,
            detected_location: None,
            location: command.location,
            id: if stored.is_empty() {
                "proxy_test".to_owned()
            } else {
                format!("proxy_test_{}", stored.len() + 1)
            },
            name: command.name,
            proxy: command.proxy,
            revision: Revision::new(1).unwrap(),
            account_count: 0,
            last_test: None,
            last_test_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        if let Some(result) = command.test {
            record.detected_location = record.detected_location_after_test(&result);
            record.last_test = Some(result);
            record.last_test_at = Some(Utc::now());
        }
        stored.push(record.clone());
        Ok(ProxyMutation {
            config_revision,
            record,
        })
    }
}

pub(super) struct SuccessfulProbe;

#[async_trait]
impl ProxyProbe for SuccessfulProbe {
    async fn test_target(
        &self,
        proxy: &gateway_core::account::OutboundProxy,
        endpoint: &str,
    ) -> gateway_admin::model::proxies::TargetProbeResult {
        assert_eq!(proxy.expose_url(), "http://proxy.example:8080/");
        assert_eq!(endpoint, "https://chatgpt.com/cdn-cgi/trace");
        TargetProbeResult {
            latency_ms: 18,
            outcome: TargetProbeOutcome::Http {
                status: 403,
                exit_ip: None,
            },
        }
    }

    async fn test(&self, proxy: ProbeRoute<'_>, detect_location: bool) -> ProxyTestResult {
        if let ProbeRoute::Proxy(proxy) = proxy {
            assert_eq!(
                proxy.expose_url(),
                "http://test-user:private-password@proxy.example:8080/"
            );
        }
        let exit_ip = match proxy {
            ProbeRoute::Proxy(_) => "203.0.113.2",
            ProbeRoute::Direct => "203.0.113.3",
            ProbeRoute::Deployment => "203.0.113.4",
        };
        ProxyTestResult {
            location: if detect_location {
                ProxyLocationDetection::Detected { location: serde_json::from_value(json!({"country":"JP","region":"Tokyo","city":"Tokyo","timezone":"Asia/Tokyo"})).unwrap() }
            } else {
                ProxyLocationDetection::NotRequested
            },
            success: true,
            latency_ms: 15,
            exit_ip: Some(exit_ip.parse().unwrap()),
            exit_ipv4: Some(exit_ip.parse().unwrap()),
            exit_ipv6: None,
            message: "Connected".to_owned(),
        }
    }
}

async fn request(
    fixture: &AdminTestFixture,
    path: &str,
    body: Option<Value>,
    authenticated: bool,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .header("x-request-id", "req_proxy_tests")
        .uri(path)
        .method(if body.is_some() { "POST" } else { "GET" });
    if authenticated {
        builder = builder.header(header::COOKIE, "cpr_session=valid-session");
    }
    let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    let response = crate::support::with_contract(
        gateway_api::admin::proxies::router::<AdminTestState>().with_state(fixture.state()),
    )
    .oneshot(
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap(),
    )
    .await
    .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    assert!(!text.contains("private-password"));
    assert!(!text.contains("test-user"));
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn proxy_routes_save_reload_test_rename_and_delete_without_exposing_credentials() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let (status, created) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([{
            "name": "  Office  ", "proxyUrl": "http://test-user:private-password@proxy.example:8080"
        }])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["items"][0]["data"]["record"]["name"], "Office");
    assert_eq!(
        created["items"][0]["data"]["record"]["hasAuthentication"],
        true
    );
    assert_eq!(
        created["items"][0]["data"]["record"]["endpoint"],
        "http://proxy.example:8080/"
    );
    assert!(
        created["items"][0]["data"]["record"]
            .get("proxyUrl")
            .is_none()
    );
    assert_eq!(created["items"][0]["data"]["record"]["accountCount"], 0);
    assert!(
        created["items"][0]["data"]["record"]
            .get("accounts")
            .is_none()
    );

    let (status, linked) = request(
        &fixture,
        "/api/admin/proxies/accounts?proxyId=proxy_test&page=2&pageSize=20&search=work",
        None,
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        linked["page"],
        json!({"page":2,"pageSize":20,"total":21,"totalPages":2})
    );
    assert_eq!(
        linked["items"],
        json!([{
            "id":"acct_linked", "name":"工作账号", "email":"work@example.invalid", "platformIcon":null,
            "provider":"openai", "enabled":true, "authenticationKind":"oauth",
            "planType":"plus", "planTypeDisplay":"Plus", "groups":[], "upstream":null
        }])
    );

    let (status, tested) = request(
        &fixture,
        "/api/admin/proxies/test",
        Some(json!([{"id": "proxy_test", "revision": 1}])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        tested["items"][0]["data"]["lastTest"]["exitIp"],
        "203.0.113.2"
    );
    let (_, listed) = request(
        &fixture,
        "/api/admin/proxies?page=1&pageSize=20",
        None,
        true,
    )
    .await;
    assert_eq!(listed["items"][0], tested["items"][0]["data"]);

    let (status, _) = request(
        &fixture,
        "/api/admin/proxies/update",
        Some(json!({"id": "proxy_test", "revision": 1, "name": "Renamed"})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, conflict) = request(
        &fixture,
        "/api/admin/proxies/test",
        Some(json!([{"id": "proxy_test", "revision": 1}])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(conflict["items"][0]["status"], "failed");
    assert_eq!(conflict["items"][0]["problem"]["status"], 409);
    let (status, _) = request(
        &fixture,
        "/api/admin/proxies/test",
        Some(json!([{"id": "proxy_test", "revision": 2}])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, deleted) = request(
        &fixture,
        "/api/admin/proxies/delete",
        Some(json!([{"id": "proxy_test", "revision": 2}])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        deleted["items"],
        json!([{"status":"succeeded","data":{"configRevision":3}}])
    );
    let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
    assert_eq!(listed["page"]["total"], 0);
}

#[tokio::test]
async fn proxy_probe_checks_unsaved_address_without_creating_or_changing_records() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let draft = json!({
        "proxyUrl": "http://test-user:private-password@proxy.example:8080"
    });
    let (status, probed) = request(
        &fixture,
        "/api/admin/proxies/probe",
        Some(draft.clone()),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        probed,
        json!({
            "location": {"status": "notRequested"},
            "success": true,
            "latencyMs": 15,
            "exitIp": "203.0.113.2",
            "exitIpv4": "203.0.113.2",
            "exitIpv6": null,
            "message": "Connected"
        })
    );
    let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
    assert_eq!(listed["page"]["total"], 0);

    let (_, created) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([{"name": "Saved", "proxyUrl": "http://saved.example:8080"}])),
        true,
    )
    .await;
    let (status, _) = request(&fixture, "/api/admin/proxies/probe", Some(draft), true).await;
    assert_eq!(status, StatusCode::OK);
    let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
    assert_eq!(listed["items"][0], created["items"][0]["data"]["record"]);
}

#[tokio::test]
async fn proxy_probe_checks_direct_egress_without_changing_saved_proxies() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let (_, created) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([{"name": "Saved", "proxyUrl": "http://saved.example:8080"}])),
        true,
    )
    .await;
    for detect_location in [false, true] {
        let (status, probed) = request(
            &fixture,
            "/api/admin/proxies/probe",
            Some(json!({"proxyUrl": "", "detectLocation": detect_location})),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(probed["success"], true);
        assert_eq!(probed["exitIpv4"], "203.0.113.3");
        assert_eq!(
            probed["location"]["status"],
            if detect_location {
                "detected"
            } else {
                "notRequested"
            }
        );
    }
    let (status, deployed) = request(
        &fixture,
        "/api/admin/proxies/probe",
        Some(json!({"proxyUrl": "", "useDeploymentProxy": true})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deployed["exitIpv4"], "203.0.113.4");
    let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
    assert_eq!(listed["page"]["total"], 1);
    assert_eq!(listed["items"][0], created["items"][0]["data"]["record"]);
}

#[tokio::test]
async fn proxy_probe_rejects_missing_or_invalid_addresses() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (body, expected) in [
        (
            json!({"proxyUrl": "http://proxy.example:8080", "useDeploymentProxy": true}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (json!({"proxyUrl": " "}), StatusCode::UNPROCESSABLE_ENTITY),
        (json!({"proxyUrl": null}), StatusCode::UNPROCESSABLE_ENTITY),
        (json!({}), StatusCode::UNPROCESSABLE_ENTITY),
        (
            json!({"proxyUrl": "ftp://test-user:private-password@proxy.example"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"proxyUrl": "http://proxy.example:8080", "name": "Not saved"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            request(&fixture, "/api/admin/proxies/probe", Some(body), true)
                .await
                .0,
            expected
        );
    }
}

#[tokio::test]
async fn proxy_routes_require_auth_and_reject_invalid_input() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    assert_eq!(
        request(&fixture, "/api/admin/proxies", None, false).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(
            &fixture,
            "/api/admin/proxies/accounts?proxyId=proxy_test",
            None,
            false
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    for (query, expected) in [
        ("", StatusCode::BAD_REQUEST),
        ("proxyId=", StatusCode::BAD_REQUEST),
        ("proxyId=proxy_test&page=0", StatusCode::BAD_REQUEST),
        (
            "proxyId=proxy_test&pageSize=0",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "proxyId=proxy_test&pageSize=201",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("proxyId=proxy_test&search=%00", StatusCode::BAD_REQUEST),
        ("proxyId=proxy_test&unknown=1", StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            request(
                &fixture,
                &format!("/api/admin/proxies/accounts?{query}"),
                None,
                true
            )
            .await
            .0,
            expected,
            "{query}"
        );
    }
    assert_eq!(
        request(
            &fixture,
            "/api/admin/proxies/accounts?proxyId=missing",
            None,
            true
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    for action in [
        "create",
        "update",
        "delete",
        "test",
        "probe",
        "accounts/remove",
    ] {
        assert_eq!(
            request(
                &fixture,
                &format!("/api/admin/proxies/{action}"),
                Some(json!({})),
                false
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
    }
    for (query, expected) in [
        ("page=0", StatusCode::BAD_REQUEST),
        ("pageSize=0", StatusCode::UNPROCESSABLE_ENTITY),
        ("pageSize=201", StatusCode::UNPROCESSABLE_ENTITY),
        ("unknown=1", StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            request(&fixture, &format!("/api/admin/proxies?{query}"), None, true)
                .await
                .0,
            expected,
            "{query}"
        );
    }
    let (status, result) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([
            {"name":" ","proxyUrl":"http://proxy.example:8080"}
        ])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["items"][0]["problem"]["status"], 422);
    let (status, _) = request(
        &fixture,
        "/api/admin/proxies/update",
        Some(json!({
            "id":"proxy_test", "revision":1, "name":"Office",
            "enabled":false, "disabledPolicy":"unknown"
        })),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    for proxy_url in ["", "ftp://test-user:private-password@proxy.example"] {
        let (status, result) = request(
            &fixture,
            "/api/admin/proxies/create",
            Some(json!([
                {"name":"Invalid", "proxyUrl":proxy_url}
            ])),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["items"][0]["problem"]["status"], 422);
    }
}

#[tokio::test]
async fn proxy_account_removal_validates_binding_and_input() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (body, expected) in [
        (
            json!({"proxyId":"", "accountId":"acct_linked"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"proxyId":"proxy_test", "accountId":""}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"proxyId":"proxy_test", "accountId":"invalid"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"proxyId":"proxy_test", "accountId":"acct_linked", "enabled":false}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            request(
                &fixture,
                "/api/admin/proxies/accounts/remove",
                Some(body),
                true
            )
            .await
            .0,
            expected
        );
    }
    let (status, result) = request(
        &fixture,
        "/api/admin/proxies/accounts/remove",
        Some(json!({"proxyId":"proxy_test", "accountId":"acct_linked"})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result, json!({"configRevision":4}));
    let (status, result) = request(
        &fixture,
        "/api/admin/proxies/accounts/remove",
        Some(json!({"proxyId":"proxy_previous", "accountId":"acct_linked"})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(result["type"], "/problems/proxy/account-binding-changed");
}

#[tokio::test]
async fn auto_location_detects_on_enable_preserves_manual_and_refreshes_only_on_explicit_test() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let manual = json!({"country":"US", "region":"California", "city":"Los Angeles", "timezone":"America/Los_Angeles"});
    let (status, created) = request(&fixture, "/api/admin/proxies/create", Some(json!([{
        "name":"Automatic", "proxyUrl":"http://test-user:private-password@proxy.example:8080", "autoLocation":true, "location":manual
    }])), true).await;
    assert_eq!(status, StatusCode::OK);
    let record = &created["items"][0]["data"]["record"];
    assert_eq!(record["autoLocation"], true);
    assert_eq!(
        record["detectedLocation"]["location"]["timezone"],
        "Asia/Tokyo"
    );
    assert_eq!(record["location"], manual);
    let (_, renamed) = request(
        &fixture,
        "/api/admin/proxies/update",
        Some(json!({
            "id":"proxy_test", "revision":1, "name":"Renamed", "autoLocation":true
        })),
        true,
    )
    .await;
    assert_eq!(
        renamed["record"]["detectedLocation"],
        record["detectedLocation"]
    );
    assert_eq!(renamed["record"]["lastTestAt"], record["lastTestAt"]);
    let (status, tested) = request(
        &fixture,
        "/api/admin/proxies/test",
        Some(json!([{"id":"proxy_test", "revision":2}])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tested["items"][0]["data"]["revision"], 3);
    assert_eq!(
        tested["items"][0]["data"]["lastTest"]["location"]["status"],
        "detected"
    );
    let (_, disabled) = request(
        &fixture,
        "/api/admin/proxies/update",
        Some(json!({
            "id":"proxy_test", "revision":3, "name":"Manual", "autoLocation":false
        })),
        true,
    )
    .await;
    assert_eq!(disabled["record"]["autoLocation"], false);
    assert_eq!(disabled["record"]["location"], manual);
    assert!(disabled["record"]["detectedLocation"].is_null());
}

#[tokio::test]
async fn manual_proxy_can_detect_location_once_without_enabling_auto_location() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let manual = json!({"country":"US", "region":"California", "city":"Los Angeles", "timezone":"America/Los_Angeles"});
    let (status, created) = request(&fixture, "/api/admin/proxies/create", Some(json!([{
        "name":"Manual", "proxyUrl":"http://test-user:private-password@proxy.example:8080", "location":manual
    }])), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["items"][0]["data"]["record"]["autoLocation"], false);

    let (status, tested) = request(
        &fixture,
        "/api/admin/proxies/test",
        Some(json!([{"id":"proxy_test", "revision":1, "detectLocation":true}])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let record = &tested["items"][0]["data"];
    assert_eq!(record["revision"], 1);
    assert_eq!(record["autoLocation"], false);
    assert_eq!(record["location"], manual);
    assert_eq!(
        record["detectedLocation"]["location"]["timezone"],
        "Asia/Tokyo"
    );
    assert_eq!(record["lastTest"]["location"]["status"], "detected");
    assert_eq!(
        record["lastTest"]["location"]["location"]["timezone"],
        "Asia/Tokyo"
    );
}

#[tokio::test]
async fn proxy_arrays_preserve_input_order_and_individual_failures() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let (status, created) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([
            {"name":"First", "proxyUrl":"http://test-user:private-password@proxy.example:8080"},
            {"name":"Duplicate", "proxyUrl":"http://test-user:private-password@proxy.example:8080"},
            {"name":" ", "proxyUrl":"http://invalid-name.example:8080"},
            {"name":"Invalid URL", "proxyUrl":"ftp://test-user:private-password@proxy.example"},
            {"name":"Last", "proxyUrl":"http://last.example:8080"}
        ])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = created["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(items[0]["data"]["record"]["name"], "First");
    assert_eq!(items[0]["data"]["configRevision"], 2);
    assert_eq!(items[1]["status"], "failed");
    assert_eq!(items[1]["problem"]["status"], 409);
    assert_eq!(items[1]["problem"]["type"], "/problems/common/conflict");
    assert!(!created.to_string().contains("private-password"));
    assert_eq!(items[2]["problem"]["status"], 422);
    assert_eq!(items[3]["problem"]["status"], 422);
    assert_eq!(items[4]["data"]["record"]["name"], "Last");
    assert_eq!(
        items[4]["data"]["configRevision"],
        items[0]["data"]["configRevision"]
    );
    let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
    assert_eq!(listed["page"]["total"], 2);

    let (status, tested) = request(
        &fixture,
        "/api/admin/proxies/test",
        Some(json!([
            {"id":"missing", "revision":1},
            {"id":"malformed", "revision":"not-a-number"},
            {"id":"proxy_test", "revision":1, "detectLocation":true},
            {"id":"proxy_test_2", "revision":2}
        ])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = tested["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(items[0]["problem"]["status"], 404);
    assert_eq!(items[1]["problem"]["status"], 422);
    assert_eq!(items[2]["data"]["id"], "proxy_test");
    assert_eq!(
        items[2]["data"]["lastTest"]["location"]["status"],
        "detected"
    );
    assert_eq!(items[3]["problem"]["status"], 409);
}

#[tokio::test]
async fn create_and_test_reports_probe_only_for_created_proxies() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let (status, response) = request(
        &fixture,
        "/api/admin/proxies/create?testAfterCreate=true",
        Some(json!([
            {"name":"First", "proxyUrl":"http://test-user:private-password@proxy.example:8080"},
            {"name":"Bad", "proxyUrl":""},

        ])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = &response["items"];
    assert_eq!(items[1]["status"], "failed");
    let item = &items[0]["data"];
    assert_eq!(item["test"]["status"], "succeeded");
    assert_eq!(item["record"]["id"], item["test"]["data"]["id"]);
    assert!(item["test"]["data"]["lastTest"]["success"].is_boolean());
}

#[tokio::test]
async fn proxy_arrays_reject_invalid_shape_and_size_before_execution() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (path, item) in [
        (
            "/api/admin/proxies/create",
            json!({"name":"Proxy", "proxyUrl":"http://proxy.example:8080"}),
        ),
        (
            "/api/admin/proxies/test",
            json!({"id":"proxy_test", "revision":1}),
        ),
        (
            "/api/admin/proxies/delete",
            json!({"id":"proxy_test", "revision":1}),
        ),
    ] {
        assert_eq!(
            request(&fixture, path, Some(item.clone()), true).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        for body in [json!([]), json!(vec![item.clone(); 101])] {
            assert_eq!(
                request(&fixture, path, Some(body), true).await.0,
                StatusCode::BAD_REQUEST
            );
        }
    }
    let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
    assert_eq!(listed["page"]["total"], 0);
}

#[tokio::test]
async fn proxy_delete_rejects_duplicates_and_keeps_conflicts_in_input_order() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let (_, created) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([
            {"name":"Keep", "proxyUrl":"http://keep.example:8080"},
            {"name":"Remove", "proxyUrl":"http://remove.example:8080"},
            {"name":"Another", "proxyUrl":"http://another.example:8080"}
        ])),
        true,
    )
    .await;
    let keep = &created["items"][0]["data"]["record"]["id"];
    let remove = &created["items"][1]["data"]["record"]["id"];
    let another = &created["items"][2]["data"]["record"]["id"];
    let delete = "/api/admin/proxies/delete";
    let mut too_many = vec![json!({"id":remove,"revision":1})];
    too_many.extend((0..100).map(|index| json!({"id":format!("other-{index}"),"revision":1})));
    let (status, error) = request(&fixture, delete, Some(json!(too_many)), true).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["params"]["limit"], 100);
    for path in ["/api/admin/proxies/test", delete] {
        for duplicate in [json!({"id":remove,"revision":2}), json!({"id":remove})] {
            let (status, _) = request(
                &fixture,
                path,
                Some(json!([{"id":remove,"revision":1}, duplicate])),
                true,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
    }

    let (status, deleted) = request(
        &fixture,
        delete,
        Some(json!([
            {"id":keep,"revision":2},
            {"id":"invalid","revision":0},
            {"id":"","revision":1},
            [keep, 1],
            {"id":another,"revision":1},
            {"id":"proxy_plugin","revision":1},
            {"id":remove,"revision":1}
        ])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = deleted["items"].as_array().unwrap();
    assert_eq!(items.len(), 7);
    assert_eq!(items[0]["problem"]["status"], 409);
    assert_eq!(items[0]["problem"]["type"], "/problems/common/conflict");
    assert_eq!(
        items[1]["problem"]["type"],
        "/problems/input/proxy-revision-invalid"
    );
    assert_eq!(items[2]["problem"]["type"], "/problems/proxy/id-invalid");
    assert_eq!(
        items[3]["problem"]["type"],
        "/problems/input/proxy-format-invalid"
    );
    assert_eq!(
        items[4],
        json!({"status":"succeeded","data":{"configRevision":3}})
    );
    assert_eq!(items[5]["problem"]["status"], 409);
    assert_eq!(
        items[5]["problem"]["type"],
        "/problems/proxy/plugin-account-reference"
    );
    assert!(!items[5].to_string().contains("private proxy association"));
    assert_eq!(items[6], items[4]);
    let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
    assert_eq!(listed["page"]["total"], 1);
    assert_eq!(&listed["items"][0]["id"], keep);
}

#[tokio::test]
async fn proxy_delete_store_failure_returns_service_unavailable_without_partial_success() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let (_, created) = request(
        &fixture,
        "/api/admin/proxies/create",
        Some(json!([{"name":"Keep", "proxyUrl":"http://keep.example:8080"}])),
        true,
    )
    .await;
    let keep = &created["items"][0]["data"]["record"]["id"];
    let (status, response) = request(
        &fixture,
        "/api/admin/proxies/delete",
        Some(json!([
            {"id":keep, "revision":1},
            {"id":"proxy_unavailable", "revision":1}
        ])),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response["type"], "/problems/common/storage-unavailable");
    assert!(!response.to_string().contains("private store failure"));
    let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
    assert_eq!(listed["page"]["total"], 1);
    assert_eq!(&listed["items"][0]["id"], keep);
}

#[tokio::test]
async fn proxy_websocket_capacity_round_trips_and_preserves_omitted_updates() {
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let (status, created) = request(&fixture, "/api/admin/proxies/create", Some(json!([
        {"name":"Limited", "proxyUrl":"http://proxy.example:8080", "maxWebsocketConnections":24},
        {"name":"Unlimited", "proxyUrl":"http://other.example:8080"}
    ])), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        created["items"][0]["data"]["record"]["maxWebsocketConnections"],
        24
    );
    assert_eq!(
        created["items"][1]["data"]["record"]["maxWebsocketConnections"],
        0
    );
    for (revision, change, expected) in [(1, None, 24), (2, Some(12), 12), (3, Some(0), 0)] {
        let mut body = json!({"id":"proxy_test", "revision":revision, "name":"Limited"});
        if let Some(limit) = change {
            body["maxWebsocketConnections"] = json!(limit);
        }
        let (status, updated) =
            request(&fixture, "/api/admin/proxies/update", Some(body), true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(updated["record"]["maxWebsocketConnections"], expected);
        let (_, listed) = request(&fixture, "/api/admin/proxies", None, true).await;
        assert_eq!(listed["items"][0]["maxWebsocketConnections"], expected);
        assert_eq!(listed["items"][1]["maxWebsocketConnections"], 0);
    }
    for invalid in [json!(-1), json!(1.5), json!(4294967296u64)] {
        let (status, result) = request(&fixture, "/api/admin/proxies/create", Some(json!([
            {"name":"Invalid", "proxyUrl":"http://invalid.example:8080", "maxWebsocketConnections":invalid}
        ])), true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["items"][0]["problem"]["status"], 422);
    }
}
