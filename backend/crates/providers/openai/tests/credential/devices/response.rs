//! 设备列表拒绝不完整响应与保护令牌会话的回归

use super::{row, service};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn rejects_partial_duplicate_and_unrecognizable_sessions() {
    let mut missing_current = row("other", false);
    missing_current
        .as_object_mut()
        .unwrap()
        .remove("is_current_device");
    for body in [
        json!({"devices":[row("current",true)],"has_more":true}),
        json!({"devices":[row("same",true),row("same",false)]}),
        json!({"devices":[missing_current]}),
        json!({"devices":[row("bad session",false)]}),
        json!({"devices":[row("",false)]}),
        json!({"devices":[row("a",true),row("b",true)]}),
        json!({"sessions":[row("a",true)]}),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/backend-api/accounts/sessions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let (service, id, _) = service(&server, "fixture-token").await;
        assert!(service.devices(&id).await.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn token_claim_protects_an_additional_session_without_exposing_ids() {
    let server = MockServer::start().await;
    let token = format!(
        "header.{}.signature",
        URL_SAFE_NO_PAD.encode(br#"{"session_id":"credential-session"}"#)
    );
    Mock::given(path("/backend-api/accounts/sessions")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"devices":[row("current-session",true),row("credential-session",false),row("other-session",false)]}))).mount(&server).await;
    let (service, id, _) = service(&server, &token).await;
    let devices = service.devices(&id).await.unwrap();
    assert!(devices.devices[0].current);
    assert!(!devices.devices[0].can_sign_out);
    assert!(devices.devices[1].credential_session);
    assert!(!devices.devices[1].can_sign_out);
    assert!(devices.devices[2].can_sign_out);
    assert!(!format!("{devices:?}").contains("credential-session"));
    assert!(!format!("{devices:?}").contains("current-session"));
}
