//! 新版原生合同直接使用许可证与体验数组，不借助旧目录夹具转换。
use crate::{
    profile::{self, ReleaseService},
    transport::AiCodeClient,
};
use gateway_core::error::ProviderErrorKind;
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

fn client(server: &MockServer) -> AiCodeClient {
    let profile = profile::default_profile(
        &ReleaseService::new(crate::support::profile::cache(), std::env::temp_dir()).unwrap(),
    );
    AiCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap()
}

#[tokio::test]
async fn native_license_keeps_first_entitlement_and_does_not_infer_a_plan() {
    let server = MockServer::start().await;
    let client = client(&server);
    for (licenses, expected) in [
        (
            json!([
                {"userTier":"free-tier","tierDisplayName":"Antigravity Starter Quota"},
                {"userTier":"g1-pro-tier","tierDisplayName":"Pro"}
            ]),
            Some(("free-tier", "Antigravity Starter Quota")),
        ),
        (
            json!([{"userTier":"unannounced-tier"}]),
            Some(("unannounced-tier", "")),
        ),
        (json!([]), None),
        (json!([{"userTier":"","tierDisplayName":"Pro"}]), None),
    ] {
        let _mock = Mock::given(method("GET"))
            .and(path("/v1alpha:fetchLicenses"))
            .and(header("authorization", "Bearer fixture"))
            .and(header("x-aicode-account-track", "consumer"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"licenses":licenses})))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        match (client.license("fixture").await, expected) {
            (Ok(license), Some((tier, name))) => {
                assert_eq!(license.user_tier, tier);
                assert_eq!(license.tier_display_name, name);
            }
            (Err(error), None) => assert_eq!(error.kind(), ProviderErrorKind::Protocol),
            _ => panic!("unexpected license result"),
        }
    }
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.body.is_empty())
    );
}

#[tokio::test]
async fn native_experiences_keep_aliases_metadata_and_only_route_enabled_targets() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/v1alpha:fetchConfig"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "availableExperiences":[
                {"name":"gemini-lite","model":{"modelId":"gemini-shared","displayName":"Gemini Lite","inputTokenLimit":1048576,"outputTokenLimit":65536,"futureModelField":{"opaque":true}},
                 "surfaceConfig":{"tags":[{"title":"Preview","description":"Available"}]}},
                {"name":"gemini-alias","model":{"modelId":"gemini-shared","displayName":"Gemini Lite"}},
                {"name":"pro-disabled","model":{"displayName":"Gemini Pro"},"surfaceConfig":{"disabled":true}}
            ],
            "agySurfaceConfig":{
                "agentExperiences":{"experienceNames":["pro-disabled"]},
                "tieredFlashLiteExperiences":{"experienceNames":["gemini-lite"]},
                "webSearchExperiences":{"experienceNames":["missing","pro-disabled","gemini-alias"]}
            }
        }))).expect(1).mount(&server).await;
    let catalog = client(&server).catalog("fixture").await.unwrap();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(
        catalog.models["gemini-lite"].max_output_tokens(),
        Some(65536)
    );
    assert_eq!(
        catalog.models["gemini-lite"].0["futureModelField"],
        json!({"opaque":true})
    );
    assert_eq!(
        catalog.models["gemini-lite"].0["surfaceConfig"]["tags"][0]["title"],
        "Preview"
    );
    assert_eq!(catalog.models["gemini-alias"].0["modelId"], "gemini-shared");
    assert!(
        catalog
            .models
            .values()
            .all(|model| model.supports_method("generateContent")
                && !model.supports_method("countTokens"))
    );
    assert_eq!(
        catalog
            .discovery_order()
            .unwrap()
            .into_keys()
            .collect::<Vec<_>>(),
        vec!["gemini-lite"]
    );
    assert_eq!(catalog.web_search_model(), Some("gemini-alias"));
}

#[tokio::test]
async fn generation_uses_selected_entitlement_without_losing_native_aicode_business_fields() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1alpha:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"candidates":[]})))
        .expect(1)
        .mount(&server)
        .await;
    client(&server).generate("free-tier", "gemini-lite", "fixture",
        br#"{"contents":[],"aicode":{"experience":"foreign","enabledCredits":["GOOGLE_ONE_AI"],"files":[{"uri":"files/business"}],"future":98765432109876543210987654},"entitlement":{"userTier":"pro"},"unknown":true}"#,
        false.into(), &[]).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let body = std::str::from_utf8(&requests[0].body).unwrap();
    let fields: std::collections::BTreeMap<&str, &serde_json::value::RawValue> =
        serde_json::from_str(body).unwrap();
    let aicode: std::collections::BTreeMap<&str, &serde_json::value::RawValue> =
        serde_json::from_str(fields["aicode"].get()).unwrap();
    assert_eq!(aicode["experience"].get(), "\"gemini-lite\"");
    assert!(!aicode.contains_key("enabledCredits"));
    assert_eq!(aicode["files"].get(), r#"[{"uri":"files/business"}]"#);
    assert_eq!(aicode["future"].get(), "98765432109876543210987654");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(fields["entitlement"].get()).unwrap(),
        json!({"userTier":"free-tier"})
    );
    assert_eq!(fields["unknown"].get(), "true");
    assert!(!fields.contains_key("request"));
}
