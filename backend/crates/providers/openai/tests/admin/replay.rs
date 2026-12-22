//! 验证 OpenAI 重放证据只比较唯一的最终出站事件，增量和截断历史不推断一致

use super::*;
use gateway_admin::model::observability::{ReplayAttempt, ReplayComparison, ReplayHistory};

fn outbound(id: &str) -> Value {
    json!({
        "fields":{"instructions":null,"tools":null,"previous_response_id":null,
            "prompt_cache_key":{"sha256":"key"}},
        "input":{"items":1,"fingerprint":{"sha256":id},"itemKinds":["message"],
            "itemHashes":[{"sha256":"one"}],"blockSize":16,"blockHashes":[{"sha256":id}]}
    })
}

fn attempt(data: &Value) -> ReplayAttempt {
    ReplayAttempt::new(
        ProviderKind::new("openai").unwrap(),
        2,
        json!({"events":[
            {"attemptIndex":1, "stage":"provider.request.outbound", "data":outbound("prior")},
            {"attemptIndex":2, "stage":"provider.request.native", "data":outbound("native")},
            {"attemptIndex":2, "stage":"provider.request.outbound", "data":data},
        ]}),
    )
}

#[tokio::test]
async fn cache_key_and_first_history_change_are_independent() {
    let bundle = initialized_test_bundle(Arc::default(), "https://example.invalid".into()).await;
    let compare = |a: &Value, b: &Value| bundle.admin.compare_replay(&attempt(a), &attempt(b));
    let mut before = outbound("parent");
    let mut first = outbound("first");
    first["input"]["items"] = json!(2);
    first["input"]["itemHashes"] = json!([{"sha256":"one"},{"sha256":"two"}]);
    assert_eq!(compare(&before, &first).history, Some(ReplayHistory::Equal));
    first["input"]["itemHashes"][0]["sha256"] = json!("changed");
    assert_eq!(
        compare(&before, &first).history,
        Some(ReplayHistory::Message)
    );
    for input in [&mut before, &mut first] {
        input["input"]["itemKinds"][0] = json!("tool_result");
    }
    assert_eq!(
        compare(&before, &first).history,
        Some(ReplayHistory::ToolResult)
    );
    for (key, expected) in [
        ("tools", ReplayHistory::Tools),
        ("instructions", ReplayHistory::Instructions),
    ] {
        first["fields"][key] = json!({"sha256":"changed"});
        assert_eq!(compare(&before, &first).history, Some(expected));
    }
    before["fields"]["previous_response_id"] = json!({"sha256":"delta"});
    let delta = compare(&before, &first);
    assert_eq!(delta.history, None);
    assert_eq!(delta.cache_key_equal, Some(true));
    first["fields"]["prompt_cache_key"] = json!({"sha256":"new"});
    assert_eq!(compare(&before, &first).cache_key_equal, Some(false));
    first["fields"]["prompt_cache_key"] = Value::Null;
    before["fields"]["prompt_cache_key"] = Value::Null;
    assert_eq!(compare(&before, &first).cache_key_equal, None);
}

#[tokio::test]
async fn incomplete_blocks_and_ambiguous_final_attempt_preserve_unknown_results() {
    let bundle = initialized_test_bundle(Arc::default(), "https://example.invalid".into()).await;
    let mut before = outbound("parent");
    let mut first = outbound("first");
    for (sample, count) in [(&mut before, 17), (&mut first, 18)] {
        sample["input"]["items"] = json!(count);
        sample["input"]["blockHashes"] = json!([{"sha256":"same"},{"sha256":count}]);
    }
    let parent = attempt(&before);
    assert_eq!(
        bundle
            .admin
            .compare_replay(&parent, &attempt(&first))
            .history,
        None
    );
    first["input"]["blockHashes"][0]["sha256"] = json!("changed");
    assert_eq!(
        bundle
            .admin
            .compare_replay(&parent, &attempt(&first))
            .history,
        Some(ReplayHistory::Input)
    );
    let event = json!({"attemptIndex":1,"stage":"provider.request.outbound","data":first});
    for events in [json!([]), json!([event, event])] {
        let ambiguous = ReplayAttempt::new(
            ProviderKind::new("openai").unwrap(),
            1,
            json!({"events":events}),
        );
        assert_eq!(
            bundle.admin.compare_replay(&parent, &ambiguous),
            ReplayComparison::default()
        );
    }
}
