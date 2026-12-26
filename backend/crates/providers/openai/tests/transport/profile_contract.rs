//! 验证各端点共用当前客户端画像并保留部署指定的驻留与路由请求头

use super::*;
use provider_openai::profile::selection::{ClientKind, ClientProfileSelection};
use provider_openai::transport::build_reqwest_client;
use uuid::Uuid;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

/// 桌面端模型走 Core，账号操作走 WebView；两者取自同一制品
#[tokio::test]
async fn desktop_endpoints_use_the_current_bundled_release() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error":"audit fixture"})))
        .expect(14)
        .mount(&server)
        .await;
    let profile = CodexWireProfileState::new(CodexWireProfile::default());
    let client = CodexBackendClient::new(
        build_reqwest_client().expect("HTTP client"),
        format!("{}/backend-api", server.uri()),
        profile.clone(),
    );
    for (core, desktop, build, chromium) in [
        ("0.152.8", "26.800.10000", "8000", 159),
        ("0.153.4", "26.901.51231", "8109", 160),
    ] {
        profile.update_bundled_release(&CodexBundledReleaseProfile {
            codex_version: core.to_owned(),
            desktop_version: desktop.to_owned(),
            desktop_build: build.to_owned(),
            chromium_major: Some(chromium),
            verified_at: Utc::now(),
        });
        let context = request_context("audit", Some("audit-account"));
        client
            .fetch_models_with_context(context, None)
            .await
            .expect_err("fixture rejection");
        client
            .fetch_usage(context)
            .await
            .expect_err("fixture rejection");
        client
            .fetch_profile_statistics(context)
            .await
            .expect_err("fixture rejection");
        assert!(
            client
                .fetch_subscription(context, "audit-account")
                .await
                .is_none()
        );
        client
            .list_rate_limit_reset_credits(context)
            .await
            .expect_err("fixture rejection");
        client
            .consume_rate_limit_reset_credit(context, None, Uuid::now_v7())
            .await
            .expect_err("fixture rejection");
        let mut body = codex_request_body("gpt-test", "", Vec::new());
        body.insert("service_tier".to_owned(), json!("priority"));
        let mut request = CodexResponsesRequest::from_body(body);
        request.force_http_sse = true;
        client
            .create_response(&request, context)
            .await
            .expect_err("fixture rejection");

        let captured = server.received_requests().await.expect("captured requests");
        for request in &captured[captured.len() - 7..] {
            let headers = &request.headers;
            let path = request.url.path();
            assert_eq!(headers["authorization"], "Bearer access-token");
            assert_eq!(headers["chatgpt-account-id"], "audit-account");
            assert_eq!(headers["originator"], "Codex Desktop");
            for forbidden in [
                "x-openai-internal-codex-residency",
                "x-codex-installation-id",
                "x-openai-attach-auth",
                "origin",
                "referer",
                "openai-beta",
            ] {
                assert!(
                    !headers.contains_key(forbidden),
                    "{}: {forbidden}",
                    request.url
                );
            }
            if path.contains("/codex/") {
                assert_eq!(headers["user-agent"], profile.snapshot().user_agent());
                assert!(
                    !headers
                        .keys()
                        .any(|key| key.as_str().starts_with("sec-ch-ua"))
                );
                assert!(!headers.contains_key("oai-did"));
                assert!(!headers.contains_key("oai-language"));
                assert_eq!(headers["version"], core);
                assert_ne!(headers["version"], desktop);
            } else {
                assert_eq!(
                    headers["user-agent"],
                    format!(
                        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{chromium}.0.0.0 Safari/537.36"
                    )
                );
                assert_eq!(
                    headers["sec-ch-ua"],
                    format!(r#""Chromium";v="{chromium}""#)
                );
                assert_eq!(headers["sec-ch-ua-mobile"], "?0");
                assert_eq!(headers["sec-ch-ua-platform"], r#""macOS""#);
                assert_eq!(headers["x-openai-web-frontend"], "codex_webview");
                assert_eq!(headers["x-openai-codex-window-type"], "electron");
                assert_eq!(headers["x-openai-codex-desktop-version"], desktop);
                assert_eq!(headers["x-openai-codex-desktop-build-flavor"], "prod");
                assert_eq!(headers["oai-language"], "en");
                assert!(!headers.contains_key("oai-did"));
                assert!(!headers.contains_key("version"));
                assert_eq!(
                    headers.contains_key("content-type"),
                    path.ends_with("/consume")
                );
            }
            if path.ends_with("/usage") {
                assert_eq!(headers["oai-app-brand"], "chatgpt");
                assert_eq!(headers["x-openai-codex-pricing-chooser"], "1");
            } else {
                assert!(!headers.contains_key("oai-app-brand"));
                assert!(!headers.contains_key("x-openai-codex-pricing-chooser"));
            }
            if request.url.path().ends_with("/responses") {
                assert_eq!(headers["accept"], "text/event-stream");
                assert_eq!(
                    headers["x-codex-routing-hint"],
                    "model=gpt-test;tier=priority"
                );
            } else {
                assert_eq!(headers["accept"], "*/*");
            }
            if request.url.path().ends_with("/models") {
                assert_eq!(
                    request.url.query(),
                    Some(format!("client_version={core}").as_str())
                );
            }
        }
    }
}

#[tokio::test]
async fn account_requests_follow_the_six_client_presets() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"rate_limit":{"limit_reached":false}})),
        )
        .expect(6)
        .mount(&server)
        .await;
    let state = CodexWireProfileState::new(CodexWireProfile::default());
    let options = state.selection_options().unwrap();
    for preset in options.expose_to_provider()["presets"].as_array().unwrap() {
        let selection: ClientProfileSelection =
            serde_json::from_value(preset["configuration"].clone()).unwrap();
        let profile = selection.resolve(&state).unwrap();
        let client = CodexBackendClient::new(
            build_reqwest_client().unwrap(),
            format!("{}/backend-api", server.uri()),
            CodexWireProfileState::new(profile.clone()),
        );
        client
            .fetch_usage(request_context("audit", Some("audit-account")))
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let headers = &requests.last().unwrap().headers;
        if profile.client_kind == ClientKind::Cli {
            assert_eq!(headers["user-agent"], profile.user_agent());
            assert!(!headers.contains_key("originator"));
            assert!(!headers.contains_key("x-openai-web-frontend"));
            assert!(
                !headers
                    .keys()
                    .any(|name| name.as_str().starts_with("sec-ch-ua"))
            );
        } else {
            let platform = if profile.os_type == "Mac OS" {
                "macOS"
            } else {
                &profile.os_type
            };
            let major = profile.chromium_major.unwrap();
            assert_eq!(headers["sec-ch-ua-platform"], format!(r#""{platform}""#));
            assert_eq!(headers["sec-ch-ua"], format!(r#""Chromium";v="{major}""#));
            assert!(
                headers["user-agent"]
                    .to_str()
                    .unwrap()
                    .contains(&format!("Chrome/{major}.0.0.0"))
            );
            assert_eq!(
                headers["x-openai-codex-desktop-version"],
                profile.desktop_version
            );
        }
    }
}

#[tokio::test]
async fn desktop_browser_identity_is_scoped_to_verified_fetch_requests() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"rate_limit":{"limit_reached":false}})),
        )
        .expect(4)
        .mount(&server)
        .await;
    let context = request_context("audit", Some("audit-account"));
    let mut legacy = serde_json::to_value(CodexWireProfile::default()).unwrap();
    legacy.as_object_mut().unwrap().remove("chromium_major");
    for profile in [
        serde_json::from_value(legacy).unwrap(),
        ClientProfileSelection {
            os_type: Some("Windows".into()),
            ..Default::default()
        }
        .resolve(&CodexWireProfileState::new(CodexWireProfile::default()))
        .unwrap(),
        CodexWireProfile {
            arch: "x86_64".into(),
            ..Default::default()
        },
        CodexWireProfile {
            exact_user_agent: Some("pinned-user-agent".into()),
            ..Default::default()
        },
    ] {
        let client = CodexBackendClient::new(
            build_reqwest_client().unwrap(),
            format!("{}/backend-api", server.uri()),
            CodexWireProfileState::new(profile.clone()),
        );
        client.fetch_usage(context).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        let headers = &requests.last().unwrap().headers;
        assert_eq!(headers["user-agent"], profile.desktop_user_agent());
        assert!(
            !headers
                .keys()
                .any(|name| name.as_str().starts_with("sec-ch-ua"))
        );
    }
    let profile = CodexWireProfile::default();
    let download = provider_openai::transport::headers::build_codex_download_headers(
        &profile,
        context.authorization,
        context.account_id,
    )
    .unwrap();
    assert_eq!(download["user-agent"], profile.desktop_user_agent());
    assert!(
        !download
            .keys()
            .any(|name| name.as_str().starts_with("sec-ch-ua"))
    );
}

#[test]
fn deployment_routing_survives_artifact_updates_and_profile_selection() {
    let mut initial = test_wire_profile().snapshot();
    initial.residency = Some("us".to_owned());
    initial.account_routing_override = Some("custom-route".to_owned());
    let profile = CodexWireProfileState::new(initial);
    profile.update_bundled_release(&CodexBundledReleaseProfile {
        codex_version: "2.0.0".to_owned(),
        desktop_version: "26.999.10000".to_owned(),
        desktop_build: "9999".to_owned(),
        chromium_major: None,
        verified_at: Utc::now(),
    });
    let snapshot = provider_openai::profile::selection::ClientProfileSelection::default()
        .resolve(&profile)
        .expect("selected profile");
    let model = provider_openai::transport::headers::build_codex_model_headers(
        &snapshot,
        "Bearer audit",
        None,
    )
    .expect("model headers");
    let account = provider_openai::transport::headers::build_codex_account_headers(
        &snapshot,
        "Bearer audit",
        None,
    )
    .expect("account headers");
    assert_eq!(model["x-openai-internal-codex-residency"], "us");
    assert_eq!(model["x-openai-account-routing-override"], "custom-route");
    assert_eq!(model["version"], "2.0.0");
    assert!(!account.contains_key("x-openai-internal-codex-residency"));
    assert!(!account.contains_key("x-openai-account-routing-override"));
}

#[tokio::test]
async fn model_transports_apply_routing_settings_with_or_without_client_headers() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use gateway_core::operation::{GenerateRequest, ProtocolPayload};

    const HEADERS: [&str; 2] = [
        "x-openai-internal-codex-residency",
        "x-openai-account-routing-override",
    ];
    for (document, expected) in [
        (r#"{}"#, [None, None]),
        (
            r#"{"residency":null,"accountRoutingOverride":null}"#,
            [None, None],
        ),
        (
            r#"{"residency":"us","accountRoutingOverride":"us"}"#,
            [Some("us"), Some("us")],
        ),
        (
            r#"{"accountRoutingOverride":"us_cr"}"#,
            [None, Some("us_cr")],
        ),
        (
            r#"{"residency":"custom-region"}"#,
            [Some("custom-region"), None],
        ),
        (
            r#"{"residency":"","accountRoutingOverride":"custom-route"}"#,
            [Some(""), Some("custom-route")],
        ),
        (
            r#"{"accountRoutingOverride":"NO_CONSTRAINT"}"#,
            [None, Some("NO_CONSTRAINT")],
        ),
    ] {
        for (websocket, has_downstream_headers) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let (base_url, capture): (
                String,
                futures::future::BoxFuture<'static, reqwest::header::HeaderMap>,
            ) = if websocket {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base_url = format!("http://{}", listener.local_addr().unwrap());
                let task = tokio::spawn(async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut headers = None;
                    let mut socket = accept_codex_test_websocket_with(stream, |request, _| {
                        headers = Some(request.headers().clone());
                    })
                    .await;
                    socket.next().await.unwrap().unwrap();
                    socket
                        .send(Message::Text(
                            completed_websocket_response("resp_routing", 1, 1).into(),
                        ))
                        .await
                        .unwrap();
                    headers.unwrap()
                });
                (base_url, Box::pin(async { task.await.unwrap() }))
            } else {
                let server = MockServer::start().await;
                Mock::given(any())
                    .respond_with(
                        ResponseTemplate::new(200)
                            .insert_header("content-type", "text/event-stream")
                            .set_body_string(format!(
                                "event: response.completed\ndata: {}\n\n",
                                completed_websocket_response("resp_routing", 1, 1),
                            )),
                    )
                    .expect(1)
                    .mount(&server)
                    .await;
                (
                    server.uri(),
                    Box::pin(async move {
                        server.received_requests().await.unwrap()[0].headers.clone()
                    }),
                )
            };
            let mut settings =
                serde_json::to_value(gateway_core::settings::OpenAiRequestSettings::default())
                    .unwrap();
            settings
                .as_object_mut()
                .unwrap()
                .extend(serde_json::from_str::<serde_json::Map<String, Value>>(document).unwrap());
            let config: gateway_core::settings::OpenAiRequestSettings =
                serde_json::from_value(settings).unwrap();
            let profile = CodexWireProfileState::new(CodexWireProfile {
                residency: config.residency,
                account_routing_override: config.account_routing_override,
                ..test_wire_profile().snapshot()
            });
            let client = CodexBackendClient::new(
                reqwest::Client::builder().no_proxy().build().unwrap(),
                base_url,
                profile,
            );
            let downstream_headers = HEADERS
                .into_iter()
                .filter(|_| has_downstream_headers)
                .flat_map(|name| {
                    ["downstream-first", "downstream-second"]
                        .map(|value| json!([name, STANDARD.encode(value)]))
                })
                .collect::<Vec<_>>();
            let payload = ProtocolPayload::json_object(
                "openai",
                codex_request_body("gpt-test", "", Vec::new()),
            )
            .unwrap()
            .with_context(Map::from_iter([
                ("opaque_request_headers".into(), json!(downstream_headers)),
                ("use_websocket".into(), json!(websocket)),
            ]));
            let request = provider_openai::encode_generate_request(
                &GenerateRequest::from_protocol_payload(payload),
                "gpt-test",
                None,
            )
            .unwrap();
            client
                .create_response(&request, request_context("req_routing", Some("account")))
                .await
                .expect("model response");
            let headers = capture.await;
            for (name, value) in HEADERS.into_iter().zip(expected) {
                assert_eq!(
                    headers
                        .get_all(name)
                        .iter()
                        .map(|value| value.to_str().unwrap())
                        .collect::<Vec<_>>(),
                    value.into_iter().collect::<Vec<_>>(),
                    "{document}, websocket={websocket}, downstream={has_downstream_headers}, {name}",
                );
            }
        }
    }
}

#[tokio::test]
async fn profile_statistics_should_fallback_when_custom_upstream_returns_404() {
    let custom_server = MockServer::start().await;
    let official_server = MockServer::start().await;

    Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/api/codex/profiles/me"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&custom_server)
        .await;

    Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/api/codex/profiles/me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "profile": {
                "display_name": "Fallback User"
            },
            "stats": {}
        })))
        .expect(1)
        .mount(&official_server)
        .await;

    let client = CodexBackendClient::new(
        build_reqwest_client().expect("HTTP client"),
        custom_server.uri(),
        test_wire_profile(),
    )
    .with_official_base_url(official_server.uri());

    let context = request_context("audit", Some("audit-account"));
    let statistics = client
        .fetch_profile_statistics(context)
        .await
        .expect("profile statistics after fallback");

    assert_eq!(statistics.display_name.as_deref(), Some("Fallback User"));
}
