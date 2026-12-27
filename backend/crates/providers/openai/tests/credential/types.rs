//! 验证 OpenAI 凭据类型的脱敏、Cookie 往返与字段约束

use chrono::Utc;
use provider_openai::credential::{
    CodexAccountProfile, CodexCookie, CodexCredentialData, CodexCredentialPrincipal,
    CodexOAuthCredentialData, CodexOAuthSecret,
};
use secrecy::SecretString;

#[test]
fn oauth_secret_debug_redacts_every_token() {
    let secret = CodexOAuthSecret {
        pat_fedramp: false,
        access_token: SecretString::from("access-private"),
        refresh_token: Some(SecretString::from("refresh-private")),
        id_token: Some(SecretString::from("id-private")),
    };
    let debug = format!("{secret:?}");
    for value in ["access-private", "refresh-private", "id-private"] {
        assert!(!debug.contains(value));
    }
}

#[test]
fn account_profile_debug_redacts_identity_fields() {
    let profile = CodexAccountProfile {
        email: Some("private@example.com".to_owned()),
        oauth_subject: "subject-private".to_owned(),
        poid: Some("poid-private".to_owned()),
        chatgpt_account_id: "chatgpt-private".to_owned(),
        chatgpt_user_id: "user-private".to_owned(),
        plan_type: Some("pro".to_owned()),
        access_token_expires_at: Some(Utc::now()),
    };
    let debug = format!("{profile:?}");
    assert!(!debug.contains("private@example.com"));
    assert!(!debug.contains("chatgpt-private"));
    assert!(!debug.contains("user-private"));
    assert!(debug.contains("pro"));
}

#[test]
fn plaintext_provider_schema_round_trips_dynamic_cookie_data() {
    let data = CodexCredentialData::OAuth(CodexOAuthCredentialData {
        pat_fedramp: false,
        transport: provider_openai::credential::ResponsesTransport::PreferWebsocket,
        schema_version: 2,
        principal: Some(CodexCredentialPrincipal {
            oauth_subject: "subject-private".to_owned(),
            poid: Some("poid-private".to_owned()),
        }),
        installation_id: "00000000-0000-4000-8000-000000000001".to_owned(),
        access_token: "at".to_owned(),
        refresh_token: Some("rt".to_owned()),
        id_token: None,
        client_id: Some("client".to_owned()),
        scopes: Some(vec!["openid".into(), "profile".into()]),
        cookies: vec![CodexCookie {
            name: "oai-did".to_owned(),
            value: "cookie-private".to_owned(),
            domain: "chatgpt.com".to_owned(),
            path: "/".to_owned(),
            host_only: false,
            secure: true,
            expires_at: None,
        }],
    });
    let encoded = serde_json::to_value(&data).expect("serialize provider JSON");
    let decoded: CodexCredentialData =
        serde_json::from_value(encoded).expect("deserialize provider JSON");
    assert_eq!(decoded.oauth().expect("OAuth data").schema_version, 2);
    assert_eq!(decoded.cookies()[0].name, "oai-did");
    assert!(!format!("{decoded:?}").contains("cookie-private"));
}

#[test]
fn provider_schema_requires_installation_id_and_rejects_unknown_fields() {
    let valid = serde_json::json!({
        "schema_version": 2,
        "principal": {"oauth_subject": "subject-private", "poid": null},
        "installation_id": "00000000-0000-4000-8000-000000000001",
        "access_token": "at",
        "cookies": []
    });
    serde_json::from_value::<CodexCredentialData>(valid.clone())
        .expect("valid credential baseline");

    let mut unknown = valid.clone();
    unknown["unknown_field"] = serde_json::json!(9);
    assert!(serde_json::from_value::<CodexCredentialData>(unknown).is_err());

    let mut missing_installation = valid;
    missing_installation
        .as_object_mut()
        .unwrap()
        .remove("installation_id");
    assert!(serde_json::from_value::<CodexCredentialData>(missing_installation).is_err());
}

#[test]
fn credential_codec_never_restores_or_exports_cloudflare_cookies() {
    use gateway_core::account::PlaintextCredential;
    use provider_openai::credential::CodexCredentialCodec;

    let cookies = ["__cf_bm", "cf_clearance", "_cfuvid", "oai-did"].map(|name| {
        serde_json::json!({
            "name": name, "value": "fixture", "domain": "chatgpt.com",
            "path": "/", "host_only": true, "secure": true, "expires_at": null,
        })
    });
    let mut credential = serde_json::json!({
        "schema_version": 2,
        "installation_id": "00000000-0000-4000-8000-000000000001",
        "access_token": "at",
        "cookies": cookies,
    });
    let encoded =
        CodexCredentialCodec::encode_complete(serde_json::from_value(credential.clone()).unwrap())
            .unwrap();
    assert_eq!(
        encoded.expose_to_provider()["cookies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let source = PlaintextCredential::new(std::mem::take(credential.as_object_mut().unwrap()));
    let runtime = CodexCredentialCodec::decode(&source).unwrap();
    assert_eq!(runtime.cookies.len(), 1);
    assert_eq!(runtime.cookies[0].name, "oai-did");
}
