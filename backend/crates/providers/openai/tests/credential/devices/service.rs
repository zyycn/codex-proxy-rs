//! 单台登出前后核对、会话保护和官方全局接口验证

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use gateway_admin::model::{AdminError, account_devices::DeviceSignOut};
use gateway_core::account::{AccountErrorReason, AccountStatus, CredentialState};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use super::{row, service};

#[tokio::test]
async fn individual_rechecks_before_and_after_and_sends_desktop_headers() {
    let server = MockServer::start().await;
    let devices = Arc::new(Mutex::new(vec![
        row("session-current", true),
        row("session-other", false),
    ]));
    let state = devices.clone();
    Mock::given(path("/backend-api/accounts/sessions"))
        .and(method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_json(json!({"devices":*state.lock().unwrap()}))
        })
        .expect(3)
        .mount(&server)
        .await;
    let state = devices.clone();
    Mock::given(path("/backend-api/accounts/sessions/revoke"))
        .and(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            assert_eq!(
                request.body_json::<Value>().unwrap(),
                json!({"session_id":"session-other"})
            );
            state
                .lock()
                .unwrap()
                .retain(|row| row["session_id"] != "session-other");
            ResponseTemplate::new(200).set_body_json(json!({}))
        })
        .expect(1)
        .mount(&server)
        .await;
    let (service, id, store) = service(&server, "fixture-token").await;
    let before = store.account(id.as_str()).unwrap();
    let list = service.devices(&id).await.unwrap();
    let result = service
        .sign_out_devices(
            &id,
            &list.version,
            DeviceSignOut::One(list.devices[1].id.clone()),
        )
        .await
        .unwrap();
    assert_eq!(result.completed, 1);
    assert!(result.problem.is_none());
    assert_eq!(store.account(id.as_str()).unwrap(), before);
    let requests = server.received_requests().await.unwrap();
    let headers = &requests[0].headers;
    assert_eq!(headers["authorization"], "Bearer fixture-token");
    assert_eq!(headers["chatgpt-account-id"], "upstream-devices");
    assert_eq!(headers["originator"], "Codex Desktop");
    assert_eq!(headers["x-openai-web-frontend"], "codex_webview");
    assert_eq!(headers["x-openai-codex-window-type"], "electron");
    assert!(!headers.contains_key("content-type"));
    assert!(!headers.contains_key("x-openai-attach-auth"));
    assert!(headers.contains_key("x-openai-codex-desktop-version"));
    let major = provider_openai::profile::CodexWireProfile::default()
        .chromium_major
        .unwrap();
    for request in &requests {
        let headers = &request.headers;
        assert_eq!(headers["sec-ch-ua"], format!(r#""Chromium";v="{major}""#));
        assert!(
            headers["user-agent"]
                .to_str()
                .unwrap()
                .contains(&format!(" Chrome/{major}.0.0.0 "))
        );
        assert_eq!(headers["sec-ch-ua-platform"], r#""macOS""#);
        assert_eq!(headers["sec-ch-ua-mobile"], "?0");
    }
    let device_id = &headers["oai-did"];
    assert!(
        requests
            .iter()
            .all(|request| request.headers["oai-did"] == device_id)
    );
}

#[tokio::test]
async fn current_missing_and_changed_credential_never_post() {
    let server = MockServer::start().await;
    Mock::given(path("/backend-api/accounts/sessions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"devices":[row("current",true)]})),
        )
        .mount(&server)
        .await;
    let (service, id, _) = service(&server, "fixture-token").await;
    let list = service.devices(&id).await.unwrap();
    for (version, operation, expected_type) in [
        (
            list.version.as_str(),
            DeviceSignOut::One(list.devices[0].id.clone()),
            "/problems/provider/device-protected",
        ),
        (
            list.version.as_str(),
            DeviceSignOut::One("unknown-hash".into()),
            "/problems/provider/device-missing",
        ),
        (
            "stale-version",
            DeviceSignOut::All,
            "/problems/provider/device-account-changed",
        ),
    ] {
        let result = service
            .sign_out_devices(&id, version, operation)
            .await
            .unwrap();
        assert_eq!(result.completed, 0);
        assert_eq!(
            AdminError::from(result.problem.unwrap()).problem().type_uri,
            expected_type
        );
    }
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method == "GET")
    );
}

#[tokio::test]
async fn individual_does_not_retry_when_upstream_rejects_credential() {
    let server = MockServer::start().await;
    Mock::given(path("/backend-api/accounts/sessions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"devices":[row("other",false)]})),
        )
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(path("/backend-api/accounts/sessions/revoke"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    let (service, id, _) = service(&server, "fixture-token").await;
    let list = service.devices(&id).await.unwrap();
    let result = service
        .sign_out_devices(
            &id,
            &list.version,
            DeviceSignOut::One(list.devices[0].id.clone()),
        )
        .await
        .unwrap();
    assert_eq!(result.completed, 0);
    assert_eq!(
        AdminError::from(result.problem.unwrap()).problem().type_uri,
        "/problems/provider/device-credential-expired"
    );
}

#[tokio::test]
async fn all_expires_access_token_after_one_bodyless_request_without_relisting() {
    let server = MockServer::start().await;
    Mock::given(path("/backend-api/accounts/sessions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"devices":[]})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/backend-api/accounts/logout_all"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    let (service, id, store) = service(&server, "fixture-token").await;
    let before = store.account(id.as_str()).unwrap();
    let list = service.devices(&id).await.unwrap();
    let result = service
        .sign_out_devices(&id, &list.version, DeviceSignOut::All)
        .await
        .unwrap();
    assert!(result.all_requested);
    assert!(result.problem.is_none());
    assert_eq!(result.completed, 0);
    let account = store.account(id.as_str()).unwrap();
    let now = SystemTime::now();
    let projection = account.status_projection(now, None);
    assert_eq!(projection.status, AccountStatus::Error);
    assert_eq!(
        projection.error_reason,
        Some(AccountErrorReason::AccessTokenExpired)
    );
    assert_eq!(account.credential_state(), CredentialState::Expired);
    assert!(
        account
            .access_token_expires_at()
            .is_some_and(|at| at <= now)
    );
    assert!(account.next_refresh_at().is_none());
    assert_ne!(account.revision(), before.revision());
    assert_eq!(account.quota(), before.quota());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].body.is_empty());
    assert!(!requests[1].headers.contains_key("content-type"));
}

#[tokio::test]
async fn html_success_and_unconfirmed_removal_are_not_reported_as_signed_out() {
    for html in [true, false] {
        let server = MockServer::start().await;
        Mock::given(path("/backend-api/accounts/sessions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"devices":[row("current",true),row("other",false)]})),
            )
            .mount(&server)
            .await;
        Mock::given(path(if html {
            "/backend-api/accounts/logout_all"
        } else {
            "/backend-api/accounts/sessions/revoke"
        }))
        .respond_with(if html {
            ResponseTemplate::new(200).set_body_raw("<html>Unavailable</html>", "text/html")
        } else {
            ResponseTemplate::new(200).set_body_json(json!({}))
        })
        .expect(1)
        .mount(&server)
        .await;
        let (service, id, store) = service(&server, "fixture-token").await;
        let before = store.account(id.as_str()).unwrap();
        let list = service.devices(&id).await.unwrap();
        let result = service
            .sign_out_devices(
                &id,
                &list.version,
                if html {
                    DeviceSignOut::All
                } else {
                    DeviceSignOut::One(list.devices[1].id.clone())
                },
            )
            .await
            .unwrap();
        assert_eq!(result.completed, 0);
        assert!(!result.all_requested);
        assert_eq!(store.account(id.as_str()).unwrap(), before);
        let problem = AdminError::from(result.problem.unwrap()).into_problem();
        assert_eq!(
            serde_json::to_value(&problem).unwrap()["outcome"],
            "unknown"
        );
        assert_eq!(
            problem.type_uri,
            if html {
                "/problems/provider/device-request-unknown"
            } else {
                "/problems/provider/device-sign-out-unknown"
            }
        );
    }
}
