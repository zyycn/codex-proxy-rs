//! 验证 xAI OIDC 发现文档的来源、必要字段与签名算法限制

use provider_xai::{
    DiscoveryDocument, FailureClass, GrokOAuthConfig, OAuthError, ProtocolViolation,
};

const VALID_DISCOVERY: &str = include_str!("fixtures/discovery.json");

#[test]
fn discovery_should_accept_official_origin_fixture() {
    let config = GrokOAuthConfig::official().expect("fixture config is valid");

    let document = DiscoveryDocument::parse(&config, VALID_DISCOVERY.as_bytes())
        .expect("official discovery fixture is valid");

    assert_eq!(document.token_endpoint().host_str(), Some("auth.x.ai"));
    assert_eq!(document.userinfo_endpoint().path(), "/oauth2/userinfo");
}

#[test]
fn discovery_rejects_cross_origin_endpoints() {
    let config = GrokOAuthConfig::official().expect("fixture config is valid");
    for field in [
        "authorization_endpoint",
        "token_endpoint",
        "jwks_uri",
        "userinfo_endpoint",
    ] {
        let mut document: serde_json::Value = serde_json::from_str(VALID_DISCOVERY).unwrap();
        document[field] = serde_json::json!("https://attacker.example/endpoint");

        let error = DiscoveryDocument::parse(&config, &serde_json::to_vec(&document).unwrap())
            .expect_err("cross-origin endpoint must fail");

        assert_eq!(error.class(), FailureClass::Security, "{field}");
    }
}

#[test]
fn discovery_rejects_insecure_or_missing_signing_algorithms() {
    const FIELD: &str = "id_token_signing_alg_values_supported";
    let config = GrokOAuthConfig::official().expect("fixture config is valid");
    for (algorithms, expected) in [
        (
            serde_json::json!(["none"]),
            ProtocolViolation::InsecureSigningAlgorithm,
        ),
        (
            serde_json::json!([]),
            ProtocolViolation::MissingField(FIELD),
        ),
    ] {
        let mut document: serde_json::Value = serde_json::from_str(VALID_DISCOVERY).unwrap();
        document[FIELD] = algorithms;
        let error = DiscoveryDocument::parse(&config, &serde_json::to_vec(&document).unwrap())
            .expect_err("invalid signing algorithms must fail");
        assert!(
            matches!(error, OAuthError::Protocol { violation, .. } if violation == expected),
            "{error:?}"
        );
    }
}
