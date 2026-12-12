//! 运行时生成签名密钥，验证动态客户端身份和不透明令牌的生命周期

use super::grant::{Error, Tokens};
use super::identity::Keys;
use aws_lc_rs::{
    rand::SystemRandom,
    rsa::{KeyPair, KeySize},
    signature::{KeyPair as _, RSA_PKCS1_SHA256},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::Utc;
use serde_json::{Value, json};
use std::time::{Duration, SystemTime};

#[test]
fn siwc_checks_signature_issuer_audience_nonce_and_time() {
    let key = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let keys = Keys::parse(
        &serde_json::to_vec(&json!({"keys":[{
            "kty":"RSA", "kid":"test", "use":"sig",
            "n":B64.encode(key.public_key().modulus().big_endian_without_leading_zero()),
            "e":B64.encode(key.public_key().exponent().big_endian_without_leading_zero())
        }]}))
        .unwrap(),
    )
    .unwrap();
    let sign = |claims: &Value| {
        let body = format!(
            "{}.{}",
            B64.encode(br#"{"alg":"RS256","kid":"test"}"#),
            B64.encode(claims.to_string())
        );
        let mut signature = vec![0; key.public_modulus_len()];
        key.sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            body.as_bytes(),
            &mut signature,
        )
        .unwrap();
        format!("{body}.{}", B64.encode(signature))
    };
    let now = Utc::now().timestamp();
    let claims = json!({
        "iss":"https://auth.openai.com","aud":"issued", "nonce":"nonce",
        "sub":"subject", "email":"user@example.org","iat":now, "exp":now+120
    });
    let verify = |token: &str| keys.verify(token, "issued", Some("nonce"));
    let valid = sign(&claims);
    let id = verify(&valid).unwrap();
    assert_eq!(id.sub, "subject");
    assert_eq!(id.email.as_deref(), Some("user@example.org"));
    let mut multi = claims.clone();
    multi["aud"] = json!(["issued", "other"]);
    assert!(verify(&sign(&multi)).is_err());
    multi["azp"] = json!("issued");
    assert!(verify(&sign(&multi)).is_ok());
    for (field, value) in [
        ("iss", json!("https://example.com")),
        ("aud", json!("wrong")),
        ("azp", json!("wrong")),
        ("nonce", json!("wrong")),
        ("iat", json!(now + 60)),
        ("sub", json!("")),
        ("exp", json!(now - 30)),
    ] {
        let mut failed = claims.clone();
        failed[field] = value;
        assert!(verify(&sign(&failed)).is_err(), "{field}");
    }
    let mut tampered = valid.into_bytes();
    let start = tampered.iter().rposition(|b| *b == b'.').unwrap() + 1;
    tampered[start] = if tampered[start] == b'A' { b'B' } else { b'A' };
    assert!(verify(std::str::from_utf8(&tampered).unwrap()).is_err());
}

#[test]
fn siwc_requires_direct_scope_and_replacement_refresh_token() {
    let now = Utc::now().timestamp();
    let response = json!({
        "token_type":"Bearer","access_token":"opaque","refresh_token":"rotated","id_token":"issued-id",
        "expires_in":3600,"earliest_refresh_at":now+3570,
    });
    let grant = |value, scope| {
        serde_json::from_value::<Tokens>(value).unwrap().into_grant(
            "installation".into(),
            "issued".into(),
            "user".into(),
            scope,
        )
    };
    assert!(grant(response.clone(), None).is_err());
    assert!(matches!(
        grant(json!({"scope":"openid email"}), None),
        Err(Error::SharingDisabled)
    ));
    assert!(matches!(
        grant(json!({"scope":"chatgpt.tokens.use.direct"}), None),
        Err(Error::Rejected)
    ));
    let scope = vec![
        "offline_access".to_owned(),
        "chatgpt.tokens.use.direct".to_owned(),
    ];
    let refreshed = grant(response.clone(), Some(scope.clone())).unwrap();
    assert_eq!(refreshed.data.refresh_token, "rotated");
    assert_eq!(refreshed.data.id_token.as_deref(), Some("issued-id"));
    assert_eq!(refreshed.data.scopes, scope);
    assert_eq!(
        refreshed.next_refresh_at,
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs((now + 3570) as u64))
    );
    assert!(refreshed.expires_at > refreshed.next_refresh_at.unwrap());
    let mut normal = response.clone();
    normal
        .as_object_mut()
        .unwrap()
        .remove("earliest_refresh_at");
    let unrestricted = grant(normal.clone(), Some(scope.clone())).unwrap();
    assert!(unrestricted.next_refresh_at.is_none());
    let instant = SystemTime::now();
    assert!(!super::grant::refresh_due(unrestricted.expires_at, instant));
    assert!(super::grant::refresh_due(instant, instant));
    normal["expires_in"] = json!(30);
    let short = grant(normal, Some(scope.clone())).unwrap();
    assert_eq!(
        short
            .expires_at
            .duration_since(short.next_refresh_at.unwrap())
            .unwrap(),
        Duration::from_secs(15)
    );
    let mut revoked = response.clone();
    revoked["scope"] = json!("offline_access");
    assert!(matches!(
        grant(revoked, Some(scope.clone())),
        Err(Error::SharingDisabled)
    ));
    let mut missing = response;
    missing["refresh_token"] = json!("");
    assert!(grant(missing, Some(scope)).is_err());
}

#[test]
fn siwc_token_failures_require_structured_revocation_evidence() {
    for body in [
        r#"{"error":"invalid_grant"}"#,
        r#"{"error":{"code":"refresh_token_reused"}}"#,
    ] {
        assert!(matches!(
            Error::from_token_response(body.as_bytes()),
            Error::Rejected
        ));
    }
    for body in [
        "invalid_grant",
        r#"{"error":{"message":"refresh_token_reused"}}"#,
        r#"{"error":"temporarily_unavailable"}"#,
    ] {
        assert!(matches!(
            Error::from_token_response(body.as_bytes()),
            Error::Unavailable
        ));
    }
}
