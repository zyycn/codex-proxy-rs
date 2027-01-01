//! 独立平台端点的二进制分段、空消息、响应元数据与结算合同

use std::{collections::BTreeMap, time::Duration};

use gateway_plugin_sdk::call::{
    model::{MAX_EXECUTION_PAYLOAD_BYTES, Usage},
    provider::{
        EndpointBinding, EndpointChunk, EndpointCredential, EndpointEvent, EndpointRequest,
        OperationId, ProviderCredential, ProviderPrice, ProviderRequest,
    },
};
use serde_json::json;

fn headers() -> Vec<(String, Vec<u8>)> {
    vec![("x-raw".into(), vec![0xff, 0]), ("x-raw".into(), vec![1])]
}

#[test]
fn request_keeps_selected_identity_and_ordered_headers_separate_from_initial_bytes() {
    let request = EndpointRequest {
        provider_id: "p-team".into(),
        operation: OperationId::new("jobs.fetch").unwrap(),
        method: "GET".into(),
        path: "/jobs/42".into(),
        parameters: BTreeMap::from([("job".into(), "42".into())]),
        query: Some("item=&item=%FF".into()),
        headers: headers(),
        websocket: true,
        client_key_id: "key".into(),
        upstream_model: Some("upstream".into()),
        account: Some(EndpointCredential {
            account_id: "account".into(),
            authentication_kind: "custom".into(),
            credential_revision: 7,
            credential: ProviderCredential {
                schema_version: 3,
                material: json!({"region":"local"}),
            },
        }),
        price: Some(ProviderPrice::Plugin {
            configuration: json!({"per_job":"0.0123"}),
        }),
        streaming: true,
    };
    let wire = request.encode(vec![0, 255, 0]).unwrap();
    let (decoded, body) = EndpointRequest::decode(&wire).unwrap();
    assert_eq!(body, [0, 255, 0]);
    assert_eq!(decoded.provider_id, "p-team");
    assert_eq!(decoded.operation.as_str(), "jobs.fetch");
    assert_eq!(decoded.method, "GET");
    assert_eq!(decoded.path, "/jobs/42");
    assert_eq!(decoded.parameters["job"], "42");
    assert_eq!(decoded.query.as_deref(), Some("item=&item=%FF"));
    assert_eq!(decoded.headers, headers());
    assert!(decoded.websocket && decoded.streaming);
    assert_eq!(decoded.client_key_id, "key");
    assert_eq!(decoded.upstream_model.as_deref(), Some("upstream"));
    let account = decoded.account.unwrap();
    assert_eq!(account.account_id, "account");
    assert_eq!(account.authentication_kind, "custom");
    assert_eq!(account.credential_revision, 7);
    assert_eq!(account.credential.schema_version, 3);
    assert!(account.credential.material["region"] == "local");
    assert!(matches!(
        decoded.price,
        Some(ProviderPrice::Plugin { configuration }) if configuration["per_job"] == "0.0123"
    ));
    assert!(ProviderRequest::decode(&wire).is_err());
    assert!(EndpointRequest::decode(&wire[..wire.len() - 1]).is_err());
}

#[test]
fn accountless_request_preserves_absent_price_model_and_query() {
    let minimal = json!({
        "provider_id":"p-team", "operation":"status", "method":"GET", "path":"/health",
        "parameters":{}, "headers":[], "client_key_id":"key"
    });
    super::super::assert_rejects_unknown_field::<EndpointRequest>(minimal.clone());
    let request: EndpointRequest = serde_json::from_value(minimal).unwrap();
    let wire = request.encode(Vec::new()).unwrap();
    let (decoded, body) = EndpointRequest::decode(&wire).unwrap();
    assert!(body.is_empty());
    assert!(decoded.account.is_none() && decoded.price.is_none());
    assert!(decoded.query.is_none() && decoded.upstream_model.is_none());
    assert!(!decoded.websocket && !decoded.streaming);
}

#[test]
fn input_and_response_keep_binary_frames_and_empty_messages_distinct_from_eof() {
    assert!(EndpointChunk::decode(&[]).is_err());
    for chunk in [
        EndpointChunk::Data(vec![0xff, 0, 1]),
        EndpointChunk::Data(Vec::new()),
        EndpointChunk::Text("汉字\0text".into()),
        EndpointChunk::Text(String::new()),
        EndpointChunk::Binary(vec![0xff, 0x80]),
        EndpointChunk::Binary(Vec::new()),
    ] {
        let original = match &chunk {
            EndpointChunk::Text(text) => text.as_bytes(),
            EndpointChunk::Data(data) | EndpointChunk::Binary(data) => data.as_slice(),
        };
        let input = chunk.clone().encode().unwrap();
        assert!(!input.is_empty() && input.ends_with(original));
        assert!(EndpointChunk::decode(&input).unwrap() == chunk);
        let response = EndpointEvent::Chunk(chunk.clone()).encode().unwrap();
        assert!(response.ends_with(original));
        assert!(EndpointEvent::decode(&response).unwrap() == EndpointEvent::Chunk(chunk));
        assert!(EndpointEvent::decode(&input).is_err());
        assert!(EndpointChunk::decode(&response).is_err());
    }
}

#[test]
fn response_preserves_duplicate_headers_binding_usage_and_explicit_zero_cost() {
    let head = EndpointEvent::Head {
        status: 202,
        headers: headers(),
    };
    assert!(head.clone().report_cost_usd("0").is_err());
    assert!(head.clone().with_provider_data(json!({})).is_err());
    assert!(EndpointEvent::decode(&head.clone().encode().unwrap()).unwrap() == head);
    let usage = Usage {
        input_tokens: Some(0),
        output_tokens: Some(9),
        ..Usage::default()
    };
    let result = EndpointEvent::Complete {
        cost_usd: None,
        binding: None,
        bound_response: None,
        usage: Some(usage.clone()),
        provider_data: None,
    }
    .report_cost_usd("0.000000000000123")
    .unwrap()
    .with_provider_data(json!({"nested":[false, {"标签":"测试"}]}))
    .unwrap()
    .bind_account("job-42", Duration::from_hours(24))
    .unwrap();
    let decoded = EndpointEvent::decode(&result.encode().unwrap()).unwrap();
    let expected = EndpointEvent::Complete {
        cost_usd: Some("0.000000000000123".into()),
        binding: Some(EndpointBinding::Bind {
            task_id: "job-42".into(),
            ttl_seconds: 86_400,
        }),
        bound_response: None,
        usage: Some(usage),
        provider_data: Some(Box::new(json!({"nested":[false, {"标签":"测试"}]}))),
    };
    assert!(decoded == expected);
    let unspecified = EndpointEvent::complete();
    let free = unspecified.clone().report_cost_usd("0").unwrap();
    for (event, cost_usd) in [(unspecified, None), (free, Some("0".into()))] {
        let expected = EndpointEvent::Complete {
            cost_usd,
            binding: None,
            bound_response: None,
            usage: None,
            provider_data: None,
        };
        assert!(EndpointEvent::decode(&event.encode().unwrap()).unwrap() == expected);
    }
}

#[test]
fn completion_carries_one_binding_action_and_keeps_the_task_id_verbatim() {
    for ttl_seconds in [1, u64::from(u32::MAX)] {
        let task_id = " 任务-42 ";
        let event = EndpointEvent::complete()
            .bind_account(task_id, Duration::from_secs(ttl_seconds))
            .unwrap()
            .report_cost_usd("0")
            .unwrap();
        let encoded = event.clone().encode().unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&encoded[12..]).unwrap(),
            json!({"kind":"complete","cost_usd":"0","binding":{
                "kind":"bind","task_id":task_id,"ttl_seconds":ttl_seconds
            }})
        );
        assert!(EndpointEvent::decode(&encoded).unwrap() == event);
    }
    let release = EndpointEvent::complete()
        .report_cost_usd("0")
        .unwrap()
        .release_binding()
        .unwrap();
    let encoded = release.encode().unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&encoded[12..]).unwrap(),
        json!({"kind":"complete","cost_usd":"0","binding":{"kind":"release"}})
    );
    assert!(matches!(
        EndpointEvent::decode(&encoded).unwrap(),
        EndpointEvent::Complete {
            binding: Some(EndpointBinding::Release),
            ..
        }
    ));
}

#[test]
fn binding_requires_a_task_and_a_positive_whole_number_of_seconds_within_range() {
    let second = Duration::from_secs(1);
    for ttl in [Duration::from_nanos(1), second + Duration::from_nanos(1)] {
        assert!(EndpointEvent::complete().bind_account("job", ttl).is_err());
    }
    for (task_id, ttl_seconds) in [
        ("job", 0),
        ("job", u64::from(u32::MAX) + 1),
        ("job", u64::MAX),
        ("", 1),
        ("　", 1),
        ("job\n", 1),
    ] {
        assert!(
            EndpointEvent::complete()
                .bind_account(task_id, Duration::from_secs(ttl_seconds))
                .is_err()
        );
        let direct = EndpointEvent::Complete {
            bound_response: None,
            binding: Some(EndpointBinding::Bind {
                task_id: task_id.into(),
                ttl_seconds,
            }),
            cost_usd: None,
            usage: None,
            provider_data: None,
        };
        assert!(direct.encode().is_err());
    }
    for event in [
        EndpointEvent::Head {
            status: 200,
            headers: vec![],
        },
        EndpointEvent::Chunk(EndpointChunk::Data(vec![])),
    ] {
        assert!(event.clone().bind_account("job", second).is_err());
        assert!(event.release_binding().is_err());
    }
}

#[test]
fn decoder_rejects_malformed_bindings_and_release_with_a_supplied_target() {
    for binding in [
        json!("job-42"),
        json!("release"),
        json!({"kind":"bind","task_id":"job"}),
        json!({"kind":"bind","task_id":"job","ttl_seconds":0}),
        json!({"kind":"bind","task_id":"job","ttl_seconds":1.5}),
        json!({"kind":"bind","task_id":"job","ttl_seconds":u64::from(u32::MAX) + 1}),
        json!({"kind":"bind","task_id":"\u{7f}","ttl_seconds":1}),
        json!({"kind":"release","task_id":"job"}),
        json!({"kind":"release","ttl_seconds":1}),
    ] {
        let metadata = serde_json::to_vec(&json!({"kind":"complete","binding":binding})).unwrap();
        let mut frame = Vec::from(*b"GPS1");
        frame.extend_from_slice(&u32::try_from(metadata.len()).unwrap().to_be_bytes());
        frame.extend_from_slice(&0u32.to_be_bytes());
        frame.extend_from_slice(&metadata);
        assert!(EndpointEvent::decode(&frame).is_err(), "{binding}");
    }
}

#[test]
fn decoders_reject_invalid_text_truncation_and_unclaimed_payloads() {
    let text = EndpointChunk::Text("x".into());
    let mut input = text.clone().encode().unwrap();
    *input.last_mut().unwrap() = 0xff;
    assert!(EndpointChunk::decode(&input).is_err());
    let chunk = EndpointEvent::Chunk(text);
    assert!(chunk.clone().report_cost_usd("0").is_err());
    assert!(chunk.clone().with_provider_data(json!({})).is_err());
    let mut event = chunk.encode().unwrap();
    for length in 0..event.len() {
        assert!(EndpointEvent::decode(&event[..length]).is_err());
    }
    *event.last_mut().unwrap() = 0xff;
    assert!(EndpointEvent::decode(&event).is_err());
    event[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(EndpointEvent::decode(&event).is_err());
    for response in [
        EndpointEvent::complete(),
        EndpointEvent::Head {
            status: 200,
            headers: vec![],
        },
    ] {
        let mut frame = response.encode().unwrap();
        frame.push(1);
        assert!(EndpointEvent::decode(&frame).is_err());
        // 附加段的声明长度也同步改成 1，仍不能在无正文事件中夹带字节
        frame[8..12].copy_from_slice(&1u32.to_be_bytes());
        assert!(EndpointEvent::decode(&frame).is_err());
    }
}

#[test]
fn initial_request_body_uses_the_hosts_own_budget() {
    let payload = vec![0x80; MAX_EXECUTION_PAYLOAD_BYTES];
    let request: EndpointRequest = serde_json::from_value(json!({
        "provider_id":"p-team", "operation":"upload", "method":"POST", "path":"/files",
        "parameters":{}, "headers":[], "client_key_id":"key"
    }))
    .unwrap();
    let encoded = request.encode(payload).unwrap();
    assert_eq!(
        EndpointRequest::decode(&encoded).unwrap().1.len(),
        MAX_EXECUTION_PAYLOAD_BYTES
    );
}

#[test]
fn input_and_response_share_the_same_exact_message_limit() {
    let maximum = EndpointChunk::MAX_BYTES;
    let chunk = EndpointChunk::Binary(vec![0x80; maximum]);
    let mut input = chunk.clone().encode().unwrap();
    assert!(EndpointChunk::decode(&input).unwrap() == chunk);
    let response = EndpointEvent::Chunk(chunk);
    let mut event = response.clone().encode().unwrap();
    assert!(EndpointEvent::decode(&event).unwrap() == response);

    // 总长仍在执行预算内，单条净荷超限时收发两端都要拒绝
    for frame in [&mut input, &mut event] {
        frame.push(0);
        frame[8..12].copy_from_slice(&u32::try_from(maximum + 1).unwrap().to_be_bytes());
        assert!(frame.len() <= MAX_EXECUTION_PAYLOAD_BYTES);
    }
    assert!(EndpointChunk::decode(&input).is_err());
    assert!(EndpointEvent::decode(&event).is_err());
    let oversized = EndpointChunk::Data(vec![0; maximum + 1]);
    assert!(oversized.clone().encode().is_err());
    assert!(EndpointEvent::Chunk(oversized).encode().is_err());
}

#[test]
fn bound_response_requires_a_task_and_keeps_the_body_out_of_metadata() {
    let bind = || {
        EndpointEvent::complete()
            .bind_account("job", Duration::from_secs(30))
            .unwrap()
    };
    let body = vec![0, 10, 128, 255];
    let reply = bind()
        .with_bound_response(201, headers(), body.clone())
        .unwrap()
        .report_cost_usd("0.05")
        .unwrap();
    let encoded = reply.clone().encode().unwrap();
    assert!(encoded.ends_with(&body));
    assert!(EndpointEvent::decode(&encoded).unwrap() == reply);
    assert!(
        reply
            .clone()
            .bind_account("other", Duration::from_secs(30))
            .is_err()
    );
    assert!(reply.release_binding().is_err());
    for status in [101, 199, 204, 205, 304, 600] {
        assert!(
            bind()
                .with_bound_response(status, vec![], body.clone())
                .is_err()
        );
    }
    assert!(
        bind()
            .with_bound_response(204, vec![], vec![])
            .unwrap()
            .encode()
            .is_ok()
    );
    assert!(
        bind()
            .with_bound_response(201, vec![], vec![0; EndpointChunk::MAX_BYTES + 1])
            .is_err()
    );
    for invalid in [
        EndpointEvent::complete(),
        EndpointEvent::complete().release_binding().unwrap(),
    ] {
        assert!(invalid.with_bound_response(201, vec![], vec![]).is_err());
    }
    let mut malformed = encoded;
    let offset = malformed
        .windows(3)
        .position(|window| window == b"201")
        .unwrap();
    malformed[offset..offset + 3].copy_from_slice(b"204");
    assert!(EndpointEvent::decode(&malformed).is_err());
}
