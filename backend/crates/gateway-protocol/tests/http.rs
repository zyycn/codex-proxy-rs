//! 验证传输头部分类，以及响应中的连接级和身份字段过滤

use gateway_protocol::http::{
    is_transport_managed_request_header, parse_retry_after_seconds, preferred_response_request_id,
    response_header_is_forwardable,
};

#[test]
fn response_request_ids_follow_official_header_priority() {
    let names = [
        "x-request-id",
        "x-oai-request-id",
        "x-openai-request-id",
        "x-ms-request-id",
    ];
    let mut headers = http::HeaderMap::new();
    for name in names {
        headers.insert(name, http::HeaderValue::from_static(name));
    }
    headers.insert("cf-ray", http::HeaderValue::from_static("trace-only"));
    for name in names {
        assert_eq!(
            preferred_response_request_id(|name| headers.get(name)?.to_str().ok()),
            Some(name),
        );
        headers.remove(name);
    }
    assert_eq!(
        preferred_response_request_id(|name| headers.get(name)?.to_str().ok()),
        None,
    );
}

#[test]
fn response_request_ids_skip_unusable_first_values_without_rewriting_headers() {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        "x-request-id",
        http::HeaderValue::from_bytes(b"\xff").unwrap(),
    );
    headers.append(
        "x-request-id",
        http::HeaderValue::from_static("second-value"),
    );
    headers.insert("x-oai-request-id", http::HeaderValue::from_static(" \t "));
    headers.insert("x-openai-request-id", http::HeaderValue::from_static(""));
    headers.insert(
        "x-ms-request-id",
        http::HeaderValue::from_static(" opaque-id "),
    );
    assert_eq!(
        preferred_response_request_id(|name| headers.get(name)?.to_str().ok()),
        Some(" opaque-id "),
    );
    assert_eq!(headers["x-request-id"].as_bytes(), b"\xff");
    assert_eq!(headers.get_all("x-request-id").iter().count(), 2);
}

#[test]
fn retry_after_should_accept_nonnegative_seconds_and_http_dates() {
    for (header, expected) in [
        (" 30 ", Some(30)),
        ("0", Some(0)),
        ("Sun, 06 Nov 1994 08:49:37 GMT", Some(0)),
        ("Sunday, 06-Nov-94 08:49:37 GMT", Some(0)),
        ("Sun Nov  6 08:49:37 1994", Some(0)),
        ("+30", None),
        ("-1", None),
        ("1.5", None),
        ("18446744073709551616", None),
        ("", None),
        ("later", None),
    ] {
        assert_eq!(parse_retry_after_seconds(header), expected, "{header}");
    }
}

#[test]
fn retry_after_http_date_should_not_round_down_the_remaining_delay() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let retry_at = UNIX_EPOCH + Duration::from_secs(now.as_secs() + 60);
    let header = httpdate::fmt_http_date(retry_at);
    let seconds = parse_retry_after_seconds(&header).expect("HTTP date");
    let remaining = retry_at.duration_since(SystemTime::now()).unwrap();
    assert!(Duration::from_secs(seconds) >= remaining);
    assert!(seconds <= 60);
}

#[test]
fn transport_headers_should_include_hop_fields_and_compression() {
    for name in [
        "accept-encoding",
        "content-encoding",
        "content-length",
        "host",
        "x-request-id",
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "sec-websocket-key",
        "sec-websocket-extensions",
    ] {
        assert!(is_transport_managed_request_header(name), "missing {name}");
    }
}

#[test]
fn transport_headers_should_leave_business_extensions_to_the_protocol_owner() {
    for name in [
        "cf-visitor",
        "cf-connecting-ip",
        "cf-connecting-ipv6",
        "cf-pseudo-ipv4",
        "cf-ray",
        "cf-ipcountry",
        "cf-warp-tag-id",
        "cf-worker",
        "cf-ew-via",
        "cf-future-proxy-field",
        "cdn-loop",
        "via",
        "forwarded",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
        "x-forwarded-port",
        "x-forwarded-prefix",
        "x-forwarded-future-field",
        "x-real-ip",
        "true-client-ip",
        "x-openai-future-mode",
        "x-custom-extension",
        "x-client-request-id",
        "session-id",
        "thread-id",
        "x-codex-turn-state",
        "x-codex-beta-features",
        "openai-beta",
        "accept",
        "content-type",
        "x-cf-business-field",
    ] {
        assert!(
            !is_transport_managed_request_header(name),
            "unexpected {name}"
        );
    }
}

#[test]
fn response_headers_should_reject_hop_credentials_and_dynamic_connection_fields() {
    let connection_options = vec!["x-hop".to_owned()];
    for name in [
        "connection",
        "x-hop",
        "content-length",
        "authorization",
        "set-cookie",
        "sec-websocket-accept",
    ] {
        assert!(
            !response_header_is_forwardable(name, &connection_options),
            "unexpectedly exposed {name}"
        );
    }
    assert!(response_header_is_forwardable(
        "x-ratelimit-remaining-requests",
        &connection_options
    ));
}
