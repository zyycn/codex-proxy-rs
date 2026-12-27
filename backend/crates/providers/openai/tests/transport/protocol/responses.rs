//! 验证 Responses 语义输出信号、传输要求与流式错误解析

use provider_openai::transport::protocol::responses::{
    CodexResponsesRequest, PreviousResponseScope, ResponsesSseFailure, TransportRequirement,
    response_event_signals, transport_requirement,
};
use serde_json::json;

use super::super::codex_request;

#[test]
fn semantic_output_should_ignore_structural_empty_and_terminal_frames() {
    for value in [
        json!({"type": "response.created", "response": {}}),
        json!({"type": "response.metadata"}),
        json!({"type": "codex.rate_limits"}),
        json!({"type": "response.in_progress", "response": {}}),
        json!({"type": "response.output_item.added", "item": {"type": "message", "content": []}}),
        json!({"type": "response.content_part.added", "part": {"type": "output_text", "text": ""}}),
        json!({"type": "response.output_text.delta", "delta": ""}),
        json!({"type": "response.reasoning_text.delta", "delta": ""}),
        json!({"type": "response.completed", "response": {"output": []}}),
        json!({"type": "response.failed", "response": {"status": "failed"}}),
        json!({"type": "error"}),
    ] {
        let signals = response_event_signals(value["type"].as_str(), &value);
        assert!(!signals.semantic_output, "not output: {value}");
    }
}

#[test]
fn response_signals_should_count_text_inside_a_completed_output_item() {
    let signals = response_event_signals(
        Some("response.output_item.done"),
        &json!({
            "item": {
                "type": "message",
                "content": [{"type": "output_text", "text": "hello"}]
            }
        }),
    );

    assert!(signals.semantic_output);
    assert!(signals.text_output);
    assert!(!signals.reasoning_output);
}

#[test]
fn nonempty_deltas_distinguish_visible_text_reasoning_and_tool_output() {
    for (event, delta, text, reasoning) in [
        ("response.output_text.delta", json!("hello"), true, false),
        (
            "response.refusal.delta",
            json!("I cannot help with that"),
            true,
            false,
        ),
        (
            "response.reasoning_text.delta",
            json!("thinking"),
            false,
            true,
        ),
        (
            "response.function_call_arguments.delta",
            json!("{\"q\":1}"),
            false,
            false,
        ),
        (
            "response.future_tool_payload.delta",
            json!({"chunk": 1}),
            false,
            false,
        ),
    ] {
        let signals = response_event_signals(Some(event), &json!({"delta": delta}));
        assert!(signals.semantic_output, "{event}");
        assert_eq!(signals.text_output, text, "{event}");
        assert_eq!(signals.reasoning_output, reasoning, "{event}");
    }
}

#[test]
fn response_signals_should_count_a_completed_hosted_tool_item() {
    let signals = response_event_signals(
        Some("response.output_item.done"),
        &json!({"item": {"type": "mcp_call", "status": "completed"}}),
    );

    assert!(signals.semantic_output);
}

#[test]
fn response_signals_should_count_a_hosted_tool_execution_phase() {
    let signals = response_event_signals(
        Some("response.code_interpreter_call.in_progress"),
        &json!({"type": "response.code_interpreter_call.in_progress"}),
    );

    assert!(signals.semantic_output);
}

#[test]
fn structured_failure_should_preserve_empty_opaque_fields() {
    let failure = ResponsesSseFailure::from_event(
        "response.failed",
        &json!({
            "response": {
                "error": {"message": "", "code": "", "type": ""}
            }
        }),
    );

    assert_eq!(failure.message, "");
    assert_eq!(failure.upstream_code.as_deref(), Some(""));
    assert_eq!(failure.upstream_type.as_deref(), Some(""));
}

#[test]
fn new_chains_allow_pre_send_http_fallback_and_connection_restart() {
    for prefer_websocket in [false, true] {
        let mut request = codex_request("gpt-test", "be brief", Vec::new());
        if prefer_websocket {
            request.use_websocket = true;
        }

        let requirement = transport_requirement(&request);
        assert_eq!(
            requirement,
            TransportRequirement::NewChain,
            "prefer_websocket={prefer_websocket}"
        );
        assert!(!requirement.requires_websocket());
        assert!(requirement.allows_pre_send_http_fallback());
        assert!(requirement.allows_connection_restart());
    }
}

#[test]
fn downstream_websocket_new_chain_should_require_pooled_websocket_without_storage() {
    for store in [None, Some(false)] {
        let mut body = serde_json::Map::new();
        if let Some(store) = store {
            body.insert("store".to_owned(), json!(store));
        }
        let mut request = CodexResponsesRequest::from_body(body);
        request.downstream_websocket_connection_id = Some("ws_downstream".to_owned());

        let requirement = transport_requirement(&request);
        assert!(requirement.requires_websocket());
        assert!(!requirement.allows_pre_send_http_fallback());
        assert!(requirement.allows_connection_restart());
    }
}

#[test]
fn downstream_websocket_new_chain_should_allow_http_when_response_is_stored() {
    let mut request = CodexResponsesRequest::from_body(serde_json::Map::from_iter([(
        "store".to_owned(),
        json!(true),
    )]));
    request.downstream_websocket_connection_id = Some("ws_downstream".to_owned());

    assert!(transport_requirement(&request).allows_pre_send_http_fallback());
}

#[test]
fn external_previous_response_allows_pre_send_http_fallback_but_not_connection_restart() {
    let mut request = codex_request("gpt-test", "be brief", Vec::new());
    request.set_previous_response_id(Some("resp_previous".to_owned()));

    let requirement = transport_requirement(&request);
    assert_eq!(requirement, TransportRequirement::ExternalUnknown);
    assert!(requirement.allows_pre_send_http_fallback());
    assert!(!requirement.allows_connection_restart());
}

#[test]
fn transport_should_allow_forced_http_sse() {
    let mut request = codex_request("gpt-test", "be brief", Vec::new());
    request.set_previous_response_id(Some("resp_previous".to_owned()));
    request.use_websocket = true;
    request.force_http_sse = true;

    assert_eq!(
        transport_requirement(&request),
        TransportRequirement::HttpRequired
    );
}

#[test]
fn connection_local_continuation_requires_the_exact_socket() {
    for prefer_websocket in [false, true] {
        let mut request = codex_request("gpt-test", "be brief", Vec::new());
        if prefer_websocket {
            request.use_websocket = true;
        }
        request.set_previous_response_id(Some("resp_previous".to_owned()));
        request.previous_response_scope = Some(PreviousResponseScope::ConnectionLocal);

        let requirement = transport_requirement(&request);
        assert_eq!(
            requirement,
            TransportRequirement::ExactWebSocketContinuation,
            "prefer_websocket={prefer_websocket}"
        );
        assert!(requirement.requires_websocket());
        assert!(!requirement.allows_pre_send_http_fallback());
        assert!(!requirement.allows_connection_restart());
    }
}

#[test]
fn warmup_with_connection_local_history_should_require_the_exact_socket() {
    let mut request = CodexResponsesRequest::from_body(
        json!({"generate":false,"store":false,"previous_response_id":"resp_previous"})
            .as_object()
            .unwrap()
            .clone(),
    );
    assert_eq!(
        transport_requirement(&request),
        TransportRequirement::ExplicitWebSocketWarmup
    );
    request.previous_response_scope = Some(PreviousResponseScope::ConnectionLocal);
    let requirement = transport_requirement(&request);
    assert_eq!(
        requirement,
        TransportRequirement::ExactWebSocketContinuation
    );
    assert!(!requirement.allows_pre_send_http_fallback());
    assert!(!requirement.allows_connection_restart());
}

#[test]
fn transport_should_require_websocket_for_store_false_warmup() {
    let mut body = serde_json::Map::new();
    body.insert("generate".to_owned(), json!(false));
    body.insert("store".to_owned(), json!(false));
    let request = CodexResponsesRequest::from_body(body);

    assert_eq!(
        transport_requirement(&request),
        TransportRequirement::ExplicitWebSocketWarmup
    );
    assert!(transport_requirement(&request).requires_websocket());
}
