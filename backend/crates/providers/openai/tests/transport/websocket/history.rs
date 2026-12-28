//! 官方历史项回传、业务变更与可信工具结果的多轮出站验证

use super::*;

struct Exchange {
    name: String,
    input: Vec<Value>,
    output: Vec<Value>,
    previous: Option<usize>,
    expected: Vec<Value>,
    request_fields: Map<String, Value>,
}

impl Exchange {
    fn full(name: String, input: Vec<Value>, output: Vec<Value>) -> Self {
        Self {
            name,
            expected: input.clone(),
            input,
            output,
            previous: None,
            request_fields: Map::new(),
        }
    }
}

#[tokio::test]
async fn http_history_matches_official_item_replay_and_preserves_business_changes() {
    // replay 由固定官方源码的 serde 声明独立生成，不调用网关投影生成预期
    let fixture: Value = serde_json::from_str(include_str!("history_items.json")).unwrap();
    let mut exchanges = Vec::new();
    for case in fixture["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let upstream = &case["upstream"];
        let replay = &case["replay"];
        let is_output = case["output"].as_bool().unwrap();
        // 同一基线分别验证等价回传及每个业务字段变化，错误信息直接给出类型和字段
        for (field, change) in std::iter::once(("", &Value::Null)).chain(
            case["changes"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(field, value)| (field.as_str(), value)),
        ) {
            let user = json!({"type":"message","role":"user","content":[{"type":"input_text","text":format!("{name}:{field}")}]});
            let next = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]});
            let first = exchanges.len();
            let input = if is_output {
                vec![user.clone()]
            } else {
                vec![user.clone(), upstream.clone()]
            };
            let output = if is_output {
                vec![upstream.clone()]
            } else {
                vec![]
            };
            exchanges.push(Exchange::full(
                format!("{name}:{field}:baseline"),
                input,
                output,
            ));
            let mut replay = replay.clone();
            if !field.is_empty() {
                let (parent, key) = field.rsplit_once('/').unwrap();
                let target = replay.pointer_mut(parent).unwrap();
                if let Some(object) = target.as_object_mut() {
                    object.insert(key.to_owned(), change.clone());
                } else {
                    target[key.parse::<usize>().unwrap()] = change.clone();
                }
            }
            let input = vec![user, replay, next.clone()];
            let expected = if field.is_empty() {
                vec![next]
            } else if field.ends_with("/prompt_cache_breakpoint") {
                // 新增音频断点仍须全量重放，出站内容应与添加断点前的官方回填一致
                vec![input[0].clone(), case["replay"].clone(), next]
            } else {
                input.clone()
            };
            exchanges.push(Exchange {
                name: format!("{name}:{field}:replay"),
                input,
                output: vec![],
                previous: field.is_empty().then_some(first),
                expected,
                request_fields: Map::new(),
            });
        }
    }
    assert_exchanges(exchanges).await;
}

#[tokio::test]
async fn http_history_reuses_consecutive_tool_turns_without_replayed_reasoning_ids() {
    let mut input = vec![json!({"role":"user","content":"start"})];
    let mut exchanges = Vec::new();
    for turn in 0..3usize {
        let call_id = format!("call_{turn}");
        let reasoning =
            json!({"type":"reasoning","summary":[],"encrypted_content":format!("cipher-{turn}")});
        let mut output = reasoning.clone();
        output["id"] = json!(format!("rs_{turn}"));
        output["content"] = json!([]);
        let tool = json!({"type":"custom_tool_call","id":format!("ctc_{turn}"),"name":"lookup","call_id":call_id,"input":"query"});
        // 前两轮分别由完整终态和流式完成项建立基线，下一轮只应上传工具结果
        exchanges.push(Exchange {
            name: format!("tool turn {turn}"),
            input: input.clone(),
            output: vec![output, tool.clone()],
            previous: turn.checked_sub(1),
            expected: vec![input.last().unwrap().clone()],
            request_fields: Map::new(),
        });
        input.extend([
            reasoning,
            tool,
            json!({"type":"custom_tool_call_output","call_id":call_id,"output":"found"}),
        ]);
    }
    assert_exchanges(exchanges).await;
}

#[tokio::test]
async fn http_history_requires_unambiguous_replay_of_encrypted_reasoning() {
    let mut exchanges = Vec::new();
    let mut full_replay = |name: &str, output: Vec<Value>, mut input: Vec<Value>| {
        let user = json!({"role":"user","content":name});
        input.insert(0, user.clone());
        exchanges.push(Exchange::full(
            format!("{name}:baseline"),
            vec![user],
            output,
        ));
        exchanges.push(Exchange::full(format!("{name}:replay"), input, vec![]));
    };
    let replay = json!({"type":"reasoning","summary":[],"encrypted_content":"cipher"});
    let mut original = replay.clone();
    original["id"] = json!("rs_first");
    let next = json!({"role":"user","content":"next"});
    for (name, field, value) in [
        ("null_id", "id", Value::Null),
        ("empty_id", "id", json!("")),
        ("different_id", "id", json!("rs_other")),
        ("changed_cipher", "encrypted_content", json!("other")),
        (
            "changed_summary",
            "summary",
            json!([{"type":"summary_text","text":"different"}]),
        ),
    ] {
        let mut changed = replay.clone();
        changed[field] = value;
        full_replay(name, vec![original.clone()], vec![changed, next.clone()]);
    }
    for (name, reference) in [
        (
            "explicit_reference",
            json!({"type":"item_reference","id":"rs_first"}),
        ),
        ("implicit_reference", json!({"id":"rs_first"})),
    ] {
        full_replay(
            name,
            vec![original.clone()],
            vec![replay.clone(), reference],
        );
    }
    let mut empty = replay.clone();
    empty["encrypted_content"] = json!("");
    let mut empty_output = empty.clone();
    empty_output["id"] = json!("rs_first");
    full_replay(
        "empty_cipher",
        vec![empty_output],
        vec![empty, next.clone()],
    );
    let mut foreign = original.clone();
    foreign["id"] = json!("other_first");
    full_replay(
        "foreign_id",
        vec![foreign],
        vec![replay.clone(), next.clone()],
    );
    let mut second = original.clone();
    second["id"] = json!("rs_second");
    // 两项密文相同，只缺其中一个 ID 时也不能猜测应沿用哪个推理项
    full_replay(
        "missing_first",
        vec![original.clone(), second.clone()],
        vec![replay.clone(), second.clone(), next.clone()],
    );
    full_replay(
        "missing_second",
        vec![original.clone(), second],
        vec![original, replay, next],
    );
    assert_exchanges(exchanges).await;
}

#[tokio::test]
async fn http_history_keeps_unknown_items_and_late_tool_results_distinct() {
    let result = json!({"type":"function_call_output","call_id":"call","output":"result",
    "internal_chat_message_metadata_passthrough":{"turn_id":"one","executed_tool_calls":[
        {"name":"lookup","arguments":{"q":1},"tool_result_metadata":{"revision":1}}
    ]}});
    let mut metadata_only = result.clone();
    metadata_only["internal_chat_message_metadata_passthrough"]["turn_id"] = json!("two");
    metadata_only["internal_chat_message_metadata_passthrough"]["executed_tool_calls"][0]["tool_result_sources"] =
        json!([{"type":"mcp","id":"source"}]);
    let mut cases = vec![("analytics", result.clone(), metadata_only, true)];
    for (field, value) in [
        ("tool_result_metadata", json!({"revision":2})),
        ("tool_result_metadata", Value::Null),
        (
            "tool_result_metadata",
            json!("omitted_due_to_size_limit (overage_bytes=128)"),
        ),
        ("name", json!("other")),
        ("arguments", json!({"q":2})),
    ] {
        let mut changed = result.clone();
        changed["internal_chat_message_metadata_passthrough"]["executed_tool_calls"][0][field] =
            value;
        cases.push((field, result.clone(), changed, false));
    }
    let mut removed = result.clone();
    removed["internal_chat_message_metadata_passthrough"]["executed_tool_calls"][0]
        .as_object_mut()
        .unwrap()
        .shift_remove("tool_result_metadata");
    cases.push(("removed_result", result.clone(), removed, false));
    let mut reordered = result.clone();
    reordered["internal_chat_message_metadata_passthrough"]["executed_tool_calls"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"name":"unobserved","arguments":{}}));
    cases.push(("call_order", result, reordered, false));
    cases.push((
        "unknown_item",
        json!({"type":"future_item","content":"one"}),
        json!({"type":"future_item","content":"two"}),
        false,
    ));
    cases.push((
        "unknown_metadata",
        json!({"type":"future_item","metadata":1}),
        json!({"type":"future_item","metadata":2}),
        false,
    ));
    cases.push((
        "unknown_content",
        json!({"type":"message","role":"assistant","content":[{"type":"future_content","data":1}]}),
        json!({"type":"message","role":"assistant","content":[{"type":"future_content","data":2}]}),
        false,
    ));
    let mut exchanges = Vec::new();
    for (index, (name, previous, current, reuse)) in cases.into_iter().enumerate() {
        let user = json!({"role":"user","content":format!("case {index}")});
        let next = json!({"role":"user","content":"next"});
        let first = exchanges.len();
        exchanges.push(Exchange::full(
            name.to_owned(),
            vec![user.clone(), previous],
            vec![],
        ));
        let input = vec![user, current, next.clone()];
        exchanges.push(Exchange {
            name: name.to_owned(),
            expected: if reuse { vec![next] } else { input.clone() },
            input,
            output: vec![],
            previous: reuse.then_some(first),
            request_fields: Map::new(),
        });
    }
    assert_exchanges(exchanges).await;
}

#[tokio::test]
async fn http_history_compares_codex_properties_and_forwards_per_response_fields() {
    // core/src/client.rs::responses_request_properties_mismatch 的全部字段
    let baseline = json!({
        "model":"model", "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
        "tool_choice":"auto", "parallel_tool_calls":true,
        "reasoning":{"effort":"high","summary":"auto"}, "store":false,"stream":true,
        "include":["reasoning.encrypted_content"], "service_tier":"auto", "prompt_cache_key":"cache",
        "prompt_cache_options":{"ttl":"30m"}, "text":{"verbosity":"medium"}
    });
    let changes = [
        ("model", json!("other"), false),
        ("tools", json!([{"type":"function","name":"other"}]), false),
        ("tool_choice", json!("required"), false),
        ("parallel_tool_calls", json!(false), false),
        ("reasoning", json!({"effort":"low","summary":"auto"}), false),
        ("store", json!(true), false),
        ("stream", json!(false), false),
        ("include", json!([]), false),
        ("service_tier", json!("priority"), false),
        ("prompt_cache_key", json!("other"), false),
        ("prompt_cache_options", json!({"ttl":"12h"}), false),
        ("text", json!({"verbosity":"high"}), false),
        ("generate", json!(false), false),
        ("client_metadata", json!({"turn_id":"next"}), true),
        (
            "stream_options",
            json!({"reasoning_summary_delivery":"sequential_cutoff"}),
            true,
        ),
        ("access_programs", json!({"cyber":"standard"}), true),
        ("request_country", json!("US"), true),
        ("instructions", json!("current instructions"), true),
        ("client_extension", json!({"turn":2}), true),
    ];
    let mut exchanges = Vec::new();
    for (field, value, reuse) in changes {
        let user = json!({"role":"user","content":field});
        let next = json!({"role":"user","content":"next"});
        let first = exchanges.len();
        let mut initial = Exchange::full(field.to_owned(), vec![user.clone()], vec![]);
        initial.request_fields = baseline.as_object().unwrap().clone();
        exchanges.push(initial);
        let input = vec![user, next.clone()];
        let mut request_fields = baseline.as_object().unwrap().clone();
        request_fields.insert(field.to_owned(), value);
        exchanges.push(Exchange {
            name: field.to_owned(),
            expected: if reuse { vec![next] } else { input.clone() },
            input,
            output: vec![],
            previous: reuse.then_some(first),
            request_fields,
        });
    }
    assert_exchanges(exchanges).await;
}

async fn assert_exchanges(exchanges: Vec<Exchange>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let outputs: Vec<_> = exchanges
        .iter()
        .map(|exchange| exchange.output.clone())
        .collect();
    let (frames, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_codex_test_websocket(socket).await;
        for (turn, output) in outputs.into_iter().enumerate() {
            let frame = ws.next().await.unwrap().unwrap().into_text().unwrap();
            frames
                .send(serde_json::from_str::<Value>(&frame).unwrap())
                .unwrap();
            for (index, item) in output.iter().enumerate() {
                for event in ["response.output_item.added", "response.output_item.done"] {
                    ws.send(Message::Text(
                        json!({"type":event,"output_index":index,"item":item})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                }
            }
            // 分别覆盖只提供流式完成项和终态同时携带完整 output 的上游
            let output = if turn % 4 == 0 { output } else { vec![] };
            ws.send(Message::Text(json!({"type":"response.completed","response":{"id":format!("resp_{turn}"),"output":output}}).to_string().into())).await.unwrap();
        }
    });
    let backend = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        format!("http://{addr}"),
        test_wire_profile(),
    )
    .with_websocket_pool(Arc::new(CodexWebSocketPool::default()));
    for exchange in exchanges {
        let mut body = codex_request_body("model", "instructions", exchange.input);
        body.extend(exchange.request_fields.clone());
        let mut request = CodexResponsesRequest::from_body(body);
        request.client_api_key_id = Some("key".into());
        request.local_conversation_id = Some("session".into());
        let original = serde_json::to_vec(request.body()).unwrap();
        timeout(Duration::from_secs(10), async {
            let started = Instant::now();
            let response = backend
                .create_response_stream_with_pool_account(
                    &mut request,
                    request_context("req", Some("acct")),
                    None,
                )
                .await
                .unwrap();
            collect_backend_response(response, started).await.unwrap();
        })
        .await
        .unwrap();
        // WS 裁剪仅影响发出的帧，HTTP 回退仍须使用原始完整输入
        assert_eq!(
            serde_json::to_vec(request.body()).unwrap(),
            original,
            "{}",
            exchange.name
        );
        let sent = seen.recv().await.unwrap();
        assert_eq!(
            sent.get("previous_response_id"),
            exchange
                .previous
                .map(|turn| json!(format!("resp_{turn}")))
                .as_ref(),
            "{}",
            exchange.name
        );
        assert_eq!(sent["input"], json!(exchange.expected), "{}", exchange.name);
        for (field, value) in exchange.request_fields {
            let mut actual = sent[&field].clone();
            if field == "client_metadata" {
                // 每轮出站补入请求时间戳，客户端提供的其余字段仍须原样保留
                actual
                    .as_object_mut()
                    .unwrap()
                    .remove("x-codex-ws-stream-request-start-ms")
                    .expect("upstream request timestamp");
            }
            // 非流式客户端由网关聚合，WS 上游始终流式；客户端 stream 变化仍须使本轮完整重放
            let expected = if field == "stream" {
                Value::Bool(true)
            } else {
                value
            };
            assert_eq!(actual, expected, "{}:{field}", exchange.name);
        }
    }
    server.await.unwrap();
}
