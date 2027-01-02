//! 验证 Client Key 管理接口的预算、密钥输入与查询合同

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeZone as _, Utc};
use gateway_admin::model::client_keys::{
    ClientKeyCursorValue, ClientKeySort, ClientKeySortField, SortDirection,
};
use gateway_api::admin::client_keys::{
    self, ClientKeyCursorData, ClientKeyListData, ClientKeyMutationRequest, ClientKeyView,
    CreateClientKeyRequest, CreatedClientKeyData, ListClientKeysQuery, MutatedClientKeyData,
    RevealedClientKeyData, UpdateClientKeyRequest, decode_client_key_cursor,
    encode_client_key_cursor,
};
use serde_json::json;

use super::{AdminTestFixture, AdminTestState};

fn app(state: AdminTestState) -> axum::Router {
    crate::support::with_contract(client_keys::router::<AdminTestState>().with_state(state))
}

#[test]
fn batch_key_form_preserves_omissions_and_accepts_explicit_zero_false_and_inheritance() {
    use gateway_api::admin::client_keys::BatchUpdateClientKeysRequest;
    use gateway_core::routing::ProviderKind;
    let parse = |value| {
        serde_json::from_value::<BatchUpdateClientKeysRequest>(value)
            .unwrap()
            .into_command()
    };
    let patch = parse(json!({
        "ids":["key_a","key_b"], "enabled":false,
        "maxConcurrency":0, "dailyLimitUsd":"0", "weeklyLimitUsd":"1.75",
        "peerSharing":{"shareQuota":false}, "providerRequestProfileOverrides":{"xai":null}
    }))
    .unwrap();
    assert_eq!(patch.enabled, Some(false));
    assert_eq!(patch.max_concurrency, Some(0));
    assert_eq!(patch.daily_limit_usd.unwrap().canonical(), "0");
    assert_eq!(patch.weekly_limit_usd.unwrap().canonical(), "1.75");
    assert_eq!(patch.peer_sharing.share_quota, Some(false));
    assert_eq!(patch.peer_sharing.enabled, None);
    assert_eq!(patch.requests_per_minute, None);
    assert_eq!(patch.group_ids, None);
    assert_eq!(patch.installation_seed, None);
    assert_eq!(
        patch
            .request_profile_override_updates
            .get(&ProviderKind::new("xai").unwrap()),
        Some(&None)
    );

    for (field, value) in [
        ("dailyLimitUsd", json!("-0.01")),
        ("weeklyLimitUsd", json!("1.00000000001")),
        ("maxConcurrency", json!(u64::MAX)),
        ("requestsPerMinute", json!(u64::MAX)),
        (
            "installationSeed",
            json!("A3A4E0BDF84447068DF8BFF10DE95B3B"),
        ),
        ("providerRequestProfileOverrides", json!({"": null})),
    ] {
        let mut payload = json!({ "ids":["key_a"] });
        payload[field] = value;
        assert_eq!(parse(payload).unwrap_err().field(), field);
    }
    let seed = "A3A4E0BD-F844-4706-8DF8-BFF10DE95B3B";
    assert_eq!(
        parse(json!({"ids":["key_a"], "installationSeed":seed}))
            .unwrap()
            .installation_seed
            .unwrap()
            .to_string(),
        seed.to_lowercase()
    );
}

#[test]
fn reset_budget_requires_an_explicit_supported_period_and_valid_key() {
    use gateway_api::admin::client_keys::ResetClientKeyBudgetRequest;
    for period in ["daily", "weekly", "all"] {
        let command = serde_json::from_value::<ResetClientKeyBudgetRequest>(
            json!({"id":"key_reset", "period":period}),
        )
        .unwrap()
        .into_command()
        .unwrap();
        assert_eq!(command.id.as_str(), "key_reset");
    }
    for payload in [
        json!({"id":"key_reset"}),
        json!({"id":"key_reset", "period":"monthly"}),
        json!({"id":"key_reset", "period":"all", "unknownField":true}),
    ] {
        assert!(serde_json::from_value::<ResetClientKeyBudgetRequest>(payload).is_err());
    }
    assert!(
        serde_json::from_value::<ResetClientKeyBudgetRequest>(json!({"id":" ", "period":"all"}))
            .unwrap()
            .into_command()
            .is_err()
    );
}

#[tokio::test]
async fn reset_budget_route_requires_admin_and_maps_missing_keys() {
    use axum::{
        body::Body,
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt as _;
    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    for (cookie, expected) in [
        ("", StatusCode::UNAUTHORIZED),
        ("cpr_session=valid-session", StatusCode::NOT_FOUND),
    ] {
        let response = app(fixture.state())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/admin/client-keys/reset-budget")
                    .header(header::COOKIE, cookie)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-request-id", "req_reset")
                    .body(Body::from(r#"{"id":"missing","period":"all"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
}

#[tokio::test]
async fn key_deletion_reports_task_bindings_only_to_admins() {
    use crate::support::{json_request, key_fixture, response_json};
    use axum::http::{Method, StatusCode, header};
    use tower::ServiceExt as _;

    let fixture = key_fixture().await;
    fixture.auth.insert_session("valid-admin");
    let app = crate::data_plane::api_router_with_admin(fixture.services);
    for authenticated in [false, true] {
        let mut request = json_request(
            Method::POST,
            "/api/admin/client-keys/delete",
            json!(["key-42"]),
        );
        if authenticated {
            request
                .headers_mut()
                .insert(header::COOKIE, "cpr_session=valid-admin".parse().unwrap());
        }
        let response = app.clone().oneshot(request).await.unwrap();
        if !authenticated {
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            continue;
        }
        assert_eq!(response.status(), StatusCode::OK);
        let error = response_json(response).await;
        assert_eq!(error["items"].as_array().unwrap().len(), 1);
        assert_eq!(error["items"][0]["status"], "failed");
        assert_eq!(error["items"][0]["problem"]["status"], 409);
        assert_eq!(
            error["items"][0]["problem"]["type"],
            "/problems/key/task-bound"
        );
        assert!(!error.to_string().contains("private task binding"));
    }
}

#[tokio::test]
async fn budget_reset_allows_admin_but_rejects_key_sessions_without_changing_usage() {
    use crate::support::{RAW_KEY, json_request, key_fixture, response_json};
    use axum::http::{Method, StatusCode, header};
    use gateway_core::policy::ClientApiKeyId;
    use tower::ServiceExt as _;

    let fixture = key_fixture().await;
    fixture.auth.insert_session("valid-admin");
    let mut record = fixture
        .services
        .client_keys()
        .reveal(&ClientApiKeyId::new("key-42").unwrap())
        .await
        .unwrap()
        .record;
    record.budget.daily_used_usd = "1.25".parse().unwrap();
    record.budget.weekly_used_usd = "4.5".parse().unwrap();
    *fixture.client_key.lock().unwrap() = Some(record);
    let app = crate::data_plane::api_router_with_admin(fixture.services.clone());
    let login = app
        .clone()
        .oneshot(json_request(
            Method::POST,
            "/api/auth/login",
            json!({"mode":"key", "apiKey":RAW_KEY}),
        ))
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let key_cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    for (cookie, expected, used) in [
        (key_cookie.as_str(), StatusCode::FORBIDDEN, "1.25"),
        ("cpr_session=valid-admin", StatusCode::OK, "0"),
    ] {
        let mut request = json_request(
            Method::POST,
            "/api/admin/client-keys/reset-budget",
            json!({"id":"key-42", "period":"daily"}),
        );
        request
            .headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            assert_eq!(response_json(response).await, json!({"id":"key-42"}));
        }
        let key = fixture.client_key.lock().unwrap().clone().unwrap();
        assert_eq!(key.budget.daily_used_usd.canonical(), used);
        assert_eq!(key.budget.weekly_used_usd.canonical(), "4.5");
    }
}

#[test]
fn custom_client_keys_preserve_visible_ascii_and_redact_debug() {
    for value in [
        "~".to_owned(),
        "key!@/sample+=value".to_owned(),
        "x".repeat(8192),
    ] {
        let request: CreateClientKeyRequest = serde_json::from_value(json!({
            "name": "custom key", "customKey": value, "groupIds": [],
            "maxConcurrency": 2, "requestsPerMinute": 0
        }))
        .unwrap();
        let debug = format!("{request:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(value.as_str()));
        let command = request.into_command().unwrap();
        assert!(!format!("{command:?}").contains(value.as_str()));
        assert_eq!(command.custom_key.unwrap().expose_for_auth(), value);
    }
}

#[test]
fn custom_client_key_is_optional_and_only_rejects_untransportable_values() {
    let payload = json!({"name": "custom key", "groupIds": [], "maxConcurrency": 0,
        "requestsPerMinute": 0});
    for value in [None, Some(json!(null)), Some(json!(""))] {
        let mut payload = payload.clone();
        if let Some(value) = value {
            payload["customKey"] = value;
        }
        let command = serde_json::from_value::<CreateClientKeyRequest>(payload)
            .unwrap()
            .into_command()
            .unwrap();
        assert!(command.custom_key.is_none());
    }
    for value in [
        " key",
        "key ",
        "key with spaces",
        "key\n",
        "key\tvalue",
        "密钥",
    ] {
        let mut payload = payload.clone();
        payload["customKey"] = json!(value);
        let error = serde_json::from_value::<CreateClientKeyRequest>(payload)
            .unwrap()
            .into_command()
            .unwrap_err();
        assert_eq!(error.field(), "customKey");
        assert!(!format!("{error:?}").contains(value));
    }
}

#[test]
fn budget_inputs_preserve_decimal_precision_and_omitted_updates() {
    let payload = json!({"name": "budget", "groupIds": [], "maxConcurrency": 3,
        "requestsPerMinute": 0, "dailyLimitUsd": "0.1234567891", "weeklyLimitUsd": "15"});
    let command = serde_json::from_value::<CreateClientKeyRequest>(payload.clone())
        .unwrap()
        .into_command()
        .unwrap();
    assert_eq!(command.budget.daily_usd.canonical(), "0.1234567891");
    assert_eq!(command.budget.weekly_usd.canonical(), "15");
    assert_eq!(command.limits.max_concurrency, 3);
    for field in ["dailyLimitUsd", "weeklyLimitUsd"] {
        for invalid in ["-1", "NaN", "1e3", "10000000000", "0.00000000001", ""] {
            let mut payload = payload.clone();
            payload[field] = json!(invalid);
            assert_eq!(
                serde_json::from_value::<CreateClientKeyRequest>(payload)
                    .unwrap()
                    .into_command()
                    .unwrap_err()
                    .field(),
                field
            );
        }
    }
    let mut update = payload;
    update["id"] = json!("key_budget");
    update.as_object_mut().unwrap().remove("dailyLimitUsd");
    update["weeklyLimitUsd"] = json!("0");
    let command = serde_json::from_value::<UpdateClientKeyRequest>(update)
        .unwrap()
        .into_command()
        .unwrap();
    assert_eq!(command.daily_limit_usd, None);
    assert_eq!(
        command.weekly_limit_usd,
        Some(gateway_core::metering::Decimal::ZERO)
    );
}

#[test]
fn client_key_queries_should_reject_unknown_zero_and_oversized_fields() {
    let unknown = serde_json::from_value::<ListClientKeysQuery>(json!({ "other": true }));
    let zero = serde_json::from_value::<ListClientKeysQuery>(json!({ "limit": 0 }))
        .expect("deserialize zero limit");
    let oversized = serde_json::from_value::<ListClientKeysQuery>(json!({
        "cursor": "a".repeat(513)
    }))
    .expect("deserialize oversized cursor");
    let oversized_search = serde_json::from_value::<ListClientKeysQuery>(json!({
        "search": "a".repeat(257)
    }))
    .expect("deserialize oversized search");
    let invalid_sort = serde_json::from_value::<ListClientKeysQuery>(json!({
        "sortBy": "plaintextKey",
        "sortDirection": "asc"
    }))
    .expect("deserialize invalid sort");

    assert!(unknown.is_err());
    assert_eq!(
        zero.into_command().expect_err("reject zero limit").field(),
        "limit"
    );
    assert_eq!(
        oversized
            .into_command()
            .expect_err("reject oversized cursor")
            .field(),
        "cursor"
    );
    assert_eq!(
        oversized_search
            .into_command()
            .expect_err("reject oversized search")
            .field(),
        "search"
    );
    assert_eq!(
        invalid_sort
            .into_command()
            .expect_err("reject invalid sort")
            .field(),
        "sortBy"
    );
    let sorted = serde_json::from_value::<ListClientKeysQuery>(json!({
        "sortBy": "lastUsedAt",
        "sortDirection": "asc"
    }))
    .expect("deserialize valid sort")
    .into_command()
    .expect("validate sort");
    assert_eq!(sorted.sort.field, ClientKeySortField::LastUsedAt,);
    assert_eq!(
        sorted.sort.direction,
        gateway_admin::model::client_keys::SortDirection::Asc,
    );
    assert_eq!(
        serde_json::from_value::<ListClientKeysQuery>(json!({ "search": "  " }))
            .expect("deserialize blank search")
            .into_command()
            .expect("normalize blank search")
            .search,
        None
    );
    assert_eq!(
        serde_json::from_value::<ListClientKeysQuery>(json!({ "limit": u16::MAX }))
            .expect("deserialize maximum u16 page size")
            .into_command()
            .expect("accept maximum u16 page size")
            .page_size
            .get(),
        u16::MAX
    );
}

#[test]
fn client_key_name_search_does_not_interpret_names_as_credentials() {
    let name = format!("sk_{}", "a".repeat(43));
    let command = serde_json::from_value::<ListClientKeysQuery>(json!({ "search": name }))
        .unwrap()
        .into_command()
        .unwrap();
    assert_eq!(command.search.as_deref(), Some(name.as_str()));
}

#[test]
fn client_key_mutations_should_validate_text_limits_and_unknown_fields() {
    let mut create = json!({
        "name": "terminal key",
        "label": "production",
        "groupIds": [],
        "maxConcurrency": 2,
        "requestsPerMinute": 60
    });
    let valid = serde_json::from_value::<CreateClientKeyRequest>(create.clone())
        .unwrap()
        .into_command()
        .unwrap();
    assert_eq!(valid.name, "terminal key");

    for (field, value) in [("name", json!(" ")), ("maxConcurrency", json!(u64::MAX))] {
        let mut invalid = create.clone();
        invalid[field] = value;
        let request = serde_json::from_value::<CreateClientKeyRequest>(invalid).unwrap();
        assert_eq!(request.into_command().unwrap_err().field(), field);
    }

    let mut update = create.clone();
    update["id"] = json!("key_1");
    serde_json::from_value::<UpdateClientKeyRequest>(update.clone())
        .unwrap()
        .into_command()
        .unwrap();
    create["unknownField"] = json!(true);
    assert!(serde_json::from_value::<CreateClientKeyRequest>(create).is_err());
    for (field, value) in [
        ("unknownField", json!(true)),
        ("customKey", json!("replacement-credential")),
    ] {
        let mut invalid = update.clone();
        invalid[field] = value;
        assert!(
            serde_json::from_value::<UpdateClientKeyRequest>(invalid).is_err(),
            "{field}"
        );
    }
    let mutation_id = serde_json::from_value::<ClientKeyMutationRequest>(json!({
        "id": "key_1"
    }))
    .expect("deserialize mutation")
    .into_id()
    .expect("validate mutation");
    assert_eq!(mutation_id, "key_1");
}

#[test]
fn client_key_cursor_should_round_trip_and_reject_noncanonical_input() {
    let created_at = Utc
        .with_ymd_and_hms(2026, 7, 18, 8, 0, 0)
        .single()
        .expect("valid time");
    let cursor = ClientKeyCursorData {
        sort: ClientKeySort {
            field: ClientKeySortField::CreatedAt,
            direction: SortDirection::Desc,
        },
        value: ClientKeyCursorValue::CreatedAt(created_at),
        id: "key_cursor".to_owned(),
    };
    let encoded = encode_client_key_cursor(&cursor).expect("encode cursor");
    let decoded = decode_client_key_cursor(&encoded).expect("decode cursor");
    let wire = json!({
        "sort": { "field": "createdAt", "direction": "desc" },
        "value": { "kind": "createdAt", "value": "2026-07-18T08:00:00Z" },
        "id": "key_cursor"
    });

    assert_eq!(decoded, cursor);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&URL_SAFE_NO_PAD.decode(&encoded).unwrap())
            .unwrap(),
        wire
    );
    assert!(!encoded.contains("key_cursor"));
    for (field, value) in [
        (
            ClientKeySortField::Name,
            ClientKeyCursorValue::Name("  ".to_owned()),
        ),
        (
            ClientKeySortField::Name,
            ClientKeyCursorValue::Enabled(true),
        ),
    ] {
        let mut invalid = cursor.clone();
        invalid.sort.field = field;
        invalid.value = value;
        assert_eq!(
            encode_client_key_cursor(&invalid).unwrap_err().field(),
            "cursor"
        );
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&invalid).unwrap());
        assert_eq!(
            decode_client_key_cursor(&encoded).unwrap_err().field(),
            "cursor"
        );
    }
    for invalid in ["", "not-base64!", "e30"] {
        assert!(decode_client_key_cursor(invalid).is_err());
    }
    for (field, value) in [
        ("unknownField", json!(true)),
        ("id", json!(" ")),
        (
            "sort",
            json!({ "field": "createdAt", "direction": "desc", "unknownField": true }),
        ),
    ] {
        let mut invalid = wire.clone();
        invalid[field] = value;
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&invalid).unwrap());
        assert_eq!(
            decode_client_key_cursor(&encoded)
                .expect_err("reject invalid cursor fields")
                .field(),
            "cursor"
        );
    }
}

#[test]
fn client_key_list_reports_current_windows_and_last_use_without_exposing_secrets() {
    let created_at = Utc
        .with_ymd_and_hms(2026, 7, 18, 8, 0, 0)
        .single()
        .expect("valid time");
    let mut record = gateway_admin::model::client_keys::ClientKeyRecord {
        validity: Default::default(),
        peer_sharing: Default::default(),
        request_profile_overrides: Default::default(),
        budget: Default::default(),
        id: gateway_core::policy::ClientApiKeyId::new("key_visible").expect("Client Key ID"),
        name: "visible".to_owned(),
        label: None,
        groups: Vec::new(),
        provider_kinds: vec![
            gateway_core::routing::ProviderKind::new("openai").expect("Provider kind"),
        ],
        prefix: "sk_visible12".to_owned(),
        enabled: true,
        limits: gateway_core::policy::RateLimits {
            max_concurrency: 2,
            requests_per_minute: 60,
        },
        created_at,
        updated_at: created_at,
        last_used_at: None,
    };
    let time = gateway_api::TimePresenter::new(Default::default());
    record.last_used_at = Some(created_at);
    record.budget.daily_used_usd = "1.25".parse().unwrap();
    record.budget.weekly_used_usd = "5.75".parse().unwrap();
    record.budget.weekly_window = Some(gateway_core::engine::budget::ClientBudgetWindow {
        start: created_at.into(),
        end: (created_at + chrono::Duration::days(7)).into(),
        explicit: false,
    });
    let view = ClientKeyView::from((record, time));
    let list =
        serde_json::to_value(ClientKeyListData::new(vec![view], None, 1)).expect("serialize list");
    assert_eq!(list["total"], 1);
    assert_eq!(list["items"][0]["id"], "key_visible");
    assert_eq!(
        list["items"][0]["providerKinds"],
        serde_json::json!(["openai"])
    );
    assert_eq!(list["items"][0]["routingScope"], "all");
    assert_eq!(list["items"][0]["maxConcurrency"], 2);
    assert_eq!(list["items"][0]["requestsPerMinute"], 60);
    assert_eq!(list["items"][0]["dailyLimitUsd"], "0");
    assert_eq!(list["items"][0]["weeklyLimitUsd"], "0");
    let item = &list["items"][0];
    assert_eq!(item["dailyUsedUsd"], "1.25");
    assert_eq!(item["weeklyUsedUsd"], "5.75");
    assert_eq!(item["weeklyResetsAt"], "2026-07-25T08:00:00Z");
    assert_eq!(item["weeklyResetsAtDisplay"], "2026-07-25 16:00:00");
    assert_eq!(item["lastUsedAt"], "2026-07-18T08:00:00Z");
    assert_eq!(item["lastUsedAtFullDisplay"], "2026-07-18 16:00:00");
    assert_eq!(
        DateTime::parse_from_rfc3339(
            list["items"][0]["createdAt"]
                .as_str()
                .expect("serialized creation timestamp")
        )
        .expect("parse serialized creation timestamp"),
        created_at.fixed_offset()
    );
    assert!(list["items"][0].get("plaintextKey").is_none());
}

#[test]
fn key_secrets_are_explicit_in_responses_and_redacted_in_debug() {
    let plaintext = format!("sk_{}", "a".repeat(43));
    let created = CreatedClientKeyData::new(
        "key_created".to_owned(),
        "sk_aaaaaaaaa".to_owned(),
        plaintext.clone(),
    );
    assert!(!format!("{created:?}").contains(&plaintext));
    let value = serde_json::to_value(created).expect("serialize created key");
    assert_eq!(value["plaintextKey"], plaintext);
    let revealed = RevealedClientKeyData::new("key_created".to_owned(), plaintext.clone());
    assert!(!format!("{revealed:?}").contains(&plaintext));
    assert_eq!(
        serde_json::to_value(revealed).expect("serialize revealed key"),
        json!({ "id": "key_created", "plaintextKey": plaintext })
    );
    assert_eq!(
        serde_json::to_value(MutatedClientKeyData::new("key_created".to_owned()))
            .expect("serialize mutation"),
        json!({ "id": "key_created" })
    );
}

#[tokio::test]
async fn reveal_route_should_use_query_id_and_no_store_response() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt as _;

    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let response = app(fixture.state())
        .oneshot(
            Request::builder()
                .uri("/api/admin/client-keys/reveal?id=key_1")
                .header(header::COOKIE, "cpr_session=valid-session")
                .header("x-request-id", "req_reveal")
                .body(Body::empty())
                .expect("reveal request"),
        )
        .await
        .expect("reveal response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store")
    );
    let body = to_bytes(response.into_body(), 4096)
        .await
        .expect("reveal body");
    let value: serde_json::Value = serde_json::from_slice(&body).expect("reveal JSON");
    assert_eq!(value["id"], "key_1");
    assert_eq!(value["plaintextKey"], format!("sk_{}", "a".repeat(43)));
}

#[tokio::test]
async fn client_key_options_require_admin_and_only_return_selection_fields() {
    use crate::support::{cookie_request, key_fixture, response_json};
    use axum::http::{Method, StatusCode};
    use gateway_core::policy::ClientApiKeyId;
    use tower::ServiceExt as _;

    let fixture = key_fixture().await;
    fixture.auth.insert_session("options-admin");
    let record = fixture
        .services
        .client_keys()
        .reveal(&ClientApiKeyId::new("key-42").unwrap())
        .await
        .unwrap()
        .record;
    let expected = json!({"id": record.id.as_str(), "name": record.name, "prefix": record.prefix, "enabled": record.enabled});
    *fixture.client_key.lock().unwrap() = Some(record);
    let app = app(fixture.state());
    let wrong_sort = encode_client_key_cursor(&ClientKeyCursorData {
        sort: ClientKeySort {
            field: ClientKeySortField::Name,
            direction: SortDirection::Asc,
        },
        value: ClientKeyCursorValue::Name("example".to_owned()),
        id: "key-42".to_owned(),
    })
    .unwrap();
    let admin = "cpr_session=options-admin";
    for (query, cookie, status) in [
        ("", "", StatusCode::UNAUTHORIZED),
        ("?groupId=bad", admin, StatusCode::UNPROCESSABLE_ENTITY),
        ("?limit=0", admin, StatusCode::UNPROCESSABLE_ENTITY),
        ("?unknown=1", admin, StatusCode::BAD_REQUEST),
        (
            &format!("?cursor={wrong_sort}"),
            admin,
            StatusCode::BAD_REQUEST,
        ),
        ("?limit=200", admin, StatusCode::OK),
        (
            "?groupId=grp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            admin,
            StatusCode::OK,
        ),
    ] {
        let mut request = cookie_request(
            Method::GET,
            &format!("/api/admin/client-keys/options{query}"),
            cookie,
        );
        request
            .headers_mut()
            .insert("x-request-id", "req_key_options".parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status, "{query}");
        if status.is_success() {
            let items = if query.starts_with("?groupId=") {
                json!([])
            } else {
                json!([expected])
            };
            assert_eq!(
                response_json(response).await,
                json!({"items":items,"nextCursor":null})
            );
        }
    }
}

#[tokio::test]
async fn key_writes_return_mutation_data_and_listing_keeps_plaintext_private() {
    use crate::support::{json_request, response_json};
    use axum::{
        body::Body,
        http::{Method, Request, StatusCode, header},
    };
    use tower::ServiceExt as _;

    let fixture = AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let router = crate::data_plane::api_router_with_admin(fixture.services);
    let mut create = json_request(
        Method::POST,
        "/api/admin/client-keys/create",
        json!({
            "name": "contract",
            "groupIds": [],
            "maxConcurrency": 2,
            "requestsPerMinute": 60,
            "dailyLimitUsd": "1.25"
        }),
    );
    create
        .headers_mut()
        .insert(header::COOKIE, "cpr_session=valid-session".parse().unwrap());
    let created = router.clone().oneshot(create).await.unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = response_json(created).await;
    let plaintext = created["plaintextKey"].as_str().expect("created plaintext");
    assert!(!plaintext.is_empty());
    let id = &created["id"];
    for (action, body) in [
        (
            "update",
            json!({"id":id,"name":"updated","groupIds":[],"maxConcurrency":1,"requestsPerMinute":60,"dailyLimitUsd":"1.25"}),
        ),
        ("disable", json!({"id":id})),
        ("enable", json!({"id":id})),
        ("batch-update", json!({"ids":[id],"enabled":false})),
    ] {
        let mut request = json_request(
            Method::POST,
            &format!("/api/admin/client-keys/{action}"),
            body,
        );
        request
            .headers_mut()
            .insert(header::COOKIE, "cpr_session=valid-session".parse().unwrap());
        let result = router.clone().oneshot(request).await.unwrap();
        assert_eq!(result.status(), StatusCode::OK, "{action}");
        let mutation = response_json(result).await;
        assert!(!mutation.to_string().contains(plaintext));
        if action == "batch-update" {
            assert_eq!(mutation["updated"], 1);
        } else {
            assert_eq!(mutation["id"], *id);
        }
    }
    let response = router
        .oneshot(
            Request::builder()
                .uri("/api/admin/client-keys?limit=65535")
                .header(header::COOKIE, "cpr_session=valid-session")
                .header("x-request-id", "req_client_keys_max_page")
                .body(Body::empty())
                .expect("client key list request"),
        )
        .await
        .expect("client key list response");

    assert_eq!(response.status(), StatusCode::OK);
    let listed = response_json(response).await;
    assert!(!listed.to_string().contains(plaintext));
    assert_eq!(listed["items"][0]["id"], created["id"]);
    assert_eq!(listed["items"][0]["name"], "updated");
    assert_eq!(listed["items"][0]["enabled"], false);
    assert_eq!(listed["items"][0]["dailyLimitUsd"], "1.25");
}

#[test]
fn profile_override_distinguishes_omission_from_explicit_inheritance() {
    for provider in ["openai", "xai", "antigravity"] {
        let decode = |body| {
            serde_json::from_value::<UpdateClientKeyRequest>(body)
                .unwrap()
                .into_command()
                .unwrap()
                .request_profile_override_updates
                .remove(&gateway_core::routing::ProviderKind::new(provider).unwrap())
        };
        let mut payload = json!({"id":"key_profile", "name":"profile", "groupIds":[], "maxConcurrency":0, "requestsPerMinute":0});
        assert_eq!(decode(payload.clone()), None);
        payload["providerRequestProfileOverrides"] = json!({(provider):null});
        assert_eq!(decode(payload.clone()), Some(None));
        payload["providerRequestProfileOverrides"][provider] = json!({"versionMode":"latest"});
        assert!(decode(payload).unwrap().is_some());
    }
}

#[test]
fn profile_override_commands_preserve_valid_provider_identifiers() {
    use gateway_core::routing::ProviderKind;
    let profile = json!({"preset":"desktop"});
    let xai = json!({"preset":"managed"});
    let request: CreateClientKeyRequest = serde_json::from_value(json!({
        "name":"profile",
        "groupIds":[],
        "maxConcurrency":0,
        "requestsPerMinute":0,
        "providerRequestProfileOverrides": {
            "openai": profile,
            "xai": xai,
            "antigravity": {"versionMode":"fixed","desktopVersion":"2.34.0"},
        },
    }))
    .unwrap();
    let command = request.into_command().unwrap();
    assert_eq!(command.request_profile_overrides.len(), 3);
    assert!(
        command
            .request_profile_overrides
            .contains_key(&gateway_core::routing::ProviderKind::new("xai").expect("Provider kind"))
    );

    let unknown: CreateClientKeyRequest = serde_json::from_value(json!({
        "name":"profile",
        "groupIds":[],
        "maxConcurrency":0,
        "requestsPerMinute":0,
        "providerRequestProfileOverrides": {"provider.example":{"preset":"managed"}},
    }))
    .unwrap();
    assert!(
        unknown
            .into_command()
            .unwrap()
            .request_profile_overrides
            .contains_key(&ProviderKind::new("provider.example").unwrap())
    );

    let unknown_clear: UpdateClientKeyRequest = serde_json::from_value(json!({
        "id":"key_profile",
        "name":"profile",
        "groupIds":[],
        "maxConcurrency":0,
        "requestsPerMinute":0,
        "providerRequestProfileOverrides": {"provider.example":null},
    }))
    .unwrap();
    assert!(
        unknown_clear
            .into_command()
            .unwrap()
            .request_profile_override_updates
            .contains_key(&ProviderKind::new("provider.example").unwrap())
    );
}

#[tokio::test]
async fn key_statistics_route_returns_calendar_days_and_shared_budget_only_to_admin() {
    use crate::support::{cookie_request, key_fixture, response_json};
    use axum::http::{Method, StatusCode};
    use gateway_core::{engine::budget::ClientBudgetWindow, policy::ClientApiKeyId};
    use tower::ServiceExt as _;

    let fixture = key_fixture().await;
    fixture.auth.insert_session("stats-admin");
    let mut record = fixture
        .services
        .client_keys()
        .reveal(&ClientApiKeyId::new("key-42").unwrap())
        .await
        .unwrap()
        .record;
    record.budget.limits.daily_usd = "3.75".parse().unwrap();
    record.budget.limits.weekly_usd = "20".parse().unwrap();
    record.budget.daily_used_usd = "1.5".parse().unwrap();
    record.budget.weekly_used_usd = "5".parse().unwrap();
    let start = Utc.with_ymd_and_hms(2026, 10, 26, 16, 0, 0).unwrap();
    record.budget.daily_window = Some(ClientBudgetWindow {
        start: start.into(),
        end: (start + chrono::Duration::days(1)).into(),
        explicit: true,
    });
    record.budget.weekly_window = Some(ClientBudgetWindow {
        start: start.into(),
        end: (start + chrono::Duration::days(7)).into(),
        explicit: true,
    });
    *fixture.client_key.lock().unwrap() = Some(record);
    let app = app(fixture.state());
    for (query, cookie, status, days) in [
        ("id=key-42", "", StatusCode::UNAUTHORIZED, 0),
        (
            "id=missing",
            "cpr_session=stats-admin",
            StatusCode::NOT_FOUND,
            0,
        ),
        (
            "id=key-42&period=today",
            "cpr_session=stats-admin",
            StatusCode::BAD_REQUEST,
            0,
        ),
        ("id=key-42", "cpr_session=stats-admin", StatusCode::OK, 7),
        (
            "id=key-42&period=30d",
            "cpr_session=stats-admin",
            StatusCode::OK,
            30,
        ),
    ] {
        let mut request = cookie_request(
            Method::GET,
            &format!("/api/admin/client-keys/statistics?{query}"),
            cookie,
        );
        request
            .headers_mut()
            .insert("x-request-id", "req_stats".parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status);
        if days > 0 {
            let body = response_json(response).await;
            assert_eq!(body["dates"].as_array().unwrap().len(), days);
            let budget = &body["budget"];
            assert_eq!(budget["dailyLimitUsd"], "3.75");
            assert_eq!(budget["weeklyLimitUsd"], "20");
            assert_eq!(budget["dailyUsedUsd"], "1.5");
            assert_eq!(budget["weeklyUsedUsd"], "5");
            assert_eq!(budget["dailyResetsAt"], "2026-10-27T16:00:00Z");
            assert_eq!(budget["weeklyResetsAt"], "2026-11-02T16:00:00Z");
            assert_eq!(budget["dailyResetsAtDisplay"], "2026-10-28 00:00:00");
            assert_eq!(budget["weeklyResetsAtDisplay"], "2026-11-03 00:00:00");
            assert!(body["series"].as_array().unwrap().is_empty());
            assert_eq!(body["modelCount"], 0);
        }
    }
    for (cookie, status) in [
        ("", StatusCode::UNAUTHORIZED),
        ("cpr_session=stats-admin", StatusCode::OK),
    ] {
        let mut request = cookie_request(
            Method::GET,
            "/api/admin/client-keys/statistics/models?id=key-42",
            cookie,
        );
        request
            .headers_mut()
            .insert("x-request-id", "req_models".parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status);
        if status == StatusCode::OK {
            assert_eq!(response_json(response).await, serde_json::json!([]));
        }
    }
}

#[tokio::test]
async fn batch_delete_stops_after_a_key_with_task_bindings() {
    use crate::support::{json_request, key_fixture, response_json};
    use axum::http::{Method, StatusCode, header};
    use tower::ServiceExt as _;
    let fixture = key_fixture().await;
    fixture.auth.insert_session("valid-admin");
    let app = crate::data_plane::api_router_with_admin(fixture.services);
    let path = "/api/admin/client-keys/delete";
    let keys = (41..=1041)
        .map(|id| format!("key-{id}"))
        .collect::<Vec<_>>();
    for (payload, expected) in [
        (json!([]), StatusCode::BAD_REQUEST),
        (json!(["key-42", "key-42"]), StatusCode::BAD_REQUEST),
        (
            json!(["key-41", "key-42", ""]),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (json!(keys), StatusCode::BAD_REQUEST),
        (json!(keys[..1000]), StatusCode::OK),
    ] {
        let mut request = json_request(Method::POST, path, payload);
        request
            .headers_mut()
            .insert(header::COOKIE, "cpr_session=valid-admin".parse().unwrap());
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::UNPROCESSABLE_ENTITY {
            let problem = response_json(response).await;
            assert_eq!(problem["errors"][0]["pointer"], "/2");
            assert_eq!(
                problem["errors"][0]["type"],
                "/problems/validation/required"
            );
            continue;
        }
        if expected == StatusCode::OK {
            let data = response_json(response).await;
            assert_eq!(data["items"].as_array().unwrap().len(), 1000);
            assert_eq!(data["items"][0]["status"], "succeeded");
            assert_eq!(data["items"][0]["data"]["configRevision"], 2);
            assert_eq!(data["items"][1]["problem"]["status"], 409);
            assert!(
                data["items"].as_array().unwrap()[2..]
                    .iter()
                    .all(|item| item["status"] == "skipped")
            );
            assert!(!data.to_string().contains("private task binding"));
        }
    }
}
