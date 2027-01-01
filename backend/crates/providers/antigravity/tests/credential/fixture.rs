//! 为原生传输回归准备经过真实授权交换和旋转刷新的测试凭据

use super::oauth::{GoogleOAuth, OAuthRegistration};
use serde_json::json;
use url::Url;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

pub(crate) fn local_oauth(origin: &str) -> GoogleOAuth {
    let config:OAuthRegistration=serde_json::from_value(json!({"client_id":"fixture-cpr","client_secret":"fixture-secret","redirect_uri":"http://127.0.0.1:8020/callback","authorization_scopes":["fixture-login"],"resource_scopes":["fixture-resource"],"resource_origin":origin})).unwrap();
    config.validate().unwrap();
    GoogleOAuth::with_endpoints(
        config,
        &format!("{origin}/token"),
        &format!("{origin}/userinfo"),
        &format!("{origin}/tokeninfo"),
    )
}

pub(crate) async fn refreshed_credential(server: &MockServer) -> (Url, String) {
    let oauth = local_oauth(&server.uri());
    let profile = crate::profile::Selection::default().resolve("2.34.0", None);
    let link = oauth.authorize_url("fixture-state", "verifier").unwrap();
    assert!(link.contains("code_challenge_method=S256"));
    let code = oauth
        .callback_code(
            "http://127.0.0.1:8020/callback?code=fixture-code&state=fixture-state",
            "fixture-state",
        )
        .unwrap();
    let token = |access, refresh| {
        ResponseTemplate::new(200).set_body_json(json!({"token_type":"Bearer","access_token":access,"refresh_token":refresh,"expires_in":3600,"scope":"openid email fixture-resource"}))
    };
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(|r: &wiremock::Request| {
            String::from_utf8_lossy(&r.body).contains("grant_type=authorization_code")
        })
        .respond_with(token("login-access", "login-refresh"))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(|r: &wiremock::Request| {
            let body = String::from_utf8_lossy(&r.body);
            body.contains("refresh_token=login-refresh") && body.contains("scope=")
        })
        .respond_with(token("initial-access", "initial-refresh"))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/userinfo"))
        .and(header("authorization", "Bearer initial-access"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"id":"user-1","email":"test@example.org","verified_email":true}),
            ),
        )
        .expect(1)
        .mount(server)
        .await;
    let grant = oauth
        .exchange(&code, "verifier", None, &profile, None)
        .await
        .unwrap();
    assert_eq!(grant.email.as_deref(), Some("test@example.org"));
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(|r: &wiremock::Request| {
            String::from_utf8_lossy(&r.body).contains("refresh_token=initial-refresh")
        })
        .respond_with(token("renewed-access", "rotated-refresh"))
        .expect(1)
        .mount(server)
        .await;
    let account_id = gateway_core::account::ProviderAccountId::new("acct_fixture").unwrap();
    let egress = gateway_egress::AccountEgress::bind(Default::default(), &account_id);
    let updated = oauth
        .refresh(&grant.material, None, &profile, &egress)
        .await
        .unwrap();
    assert_eq!(updated.material.refresh_token, "rotated-refresh");
    (
        oauth.resource_origin().clone(),
        updated.material.access_token,
    )
}
