//! 局部隐私事务的跨副本回滚、上下文定位失效与编码大小边界

use super::{policy, rule, sample, workspace_rule};
use gateway_core::settings::privacy::*;
use provider_openai::transport::privacy::{compile, preview};
use serde_json::{Value, json};

fn git_item(value: Value) -> Value {
    json!({"role":"user","content":[{"type":"input_text","text":format!(
        "<external_codex_git_state><environment_context><git>{value}</git></environment_context></external_codex_git_state>"
    )}]})
}

#[test]
fn failed_metadata_rule_preserves_body_headers_and_independent_metadata() {
    let mut request = sample(
        vec![rule(
            PrivacyScope::TurnMetadata,
            "$.secret",
            PrivacyAction::RemoveField,
        )],
        json!({"turnMetadata":{"secret":true},"client_metadata":{"turnMetadata":42}}),
    );
    request.policy.on_error = PrivacyFailureMode::SkipRule;
    request.turn_metadata = Some(r#"{"secret":true}"#.into());
    request.headers.insert(
        "x-codex-turn-metadata".into(),
        vec![r#"{"secret":true}"#.into()],
    );
    let output = preview(request.clone()).unwrap();
    assert_eq!(output.body, request.body);
    assert_eq!(output.headers, request.headers);
    assert_eq!(output.turn_metadata, request.turn_metadata);
    assert_eq!(output.outcomes[0].status, "skipped");
}

#[test]
fn malformed_later_git_copy_rolls_back_workspace_and_all_snapshots() {
    let first = git_item(json!({"secret":true}));
    let second = json!({"type":"function_call_output","namespace":"agent","name":"codex_git_state",
        "output":"<environment_context><git>invalid</git></environment_context>"});
    let body = json!({"input":[first,second],
        "turn_metadata":{"workspaces":{"/Users/alex/projects/private":{"has_changes":true}}}});
    let mut request = sample(vec![workspace_rule("user")], body.clone());
    request
        .headers
        .insert("session-id".into(), vec!["sample-session".into()]);
    assert!(preview(request.clone()).is_err());
    request.policy.on_error = PrivacyFailureMode::SkipRule;
    let output = preview(request).unwrap();
    assert_eq!(output.body, body);
    assert_eq!(output.outcomes[0].status, "skipped");
}

#[test]
fn body_deletion_invalidates_context_positions_between_rules() {
    let first = rule(
        PrivacyScope::DesktopGitContext,
        "$.first",
        PrivacyAction::RemoveField,
    );
    let mut delete = rule(
        PrivacyScope::RequestBody,
        "$.input[0]",
        PrivacyAction::RemoveField,
    );
    delete.id = "delete".into();
    let mut last = rule(
        PrivacyScope::DesktopGitContext,
        "$.last",
        PrivacyAction::RemoveField,
    );
    last.id = "last".into();
    let output = preview(sample(
        vec![first, delete, last],
        json!({"input":[
            git_item(json!({"first":1})),git_item(json!({"first":1,"last":2,"keep":true}))
        ]}),
    ))
    .unwrap();
    assert_eq!(
        output
            .outcomes
            .iter()
            .map(|o| o.matches)
            .collect::<Vec<_>>(),
        vec![2, 1, 1]
    );
    assert_eq!(
        output.body,
        json!({"input":[git_item(json!({"keep":true}))]})
    );
}

#[test]
fn aggregate_body_deletion_invalidates_context_positions_between_steps() {
    let mut grouped = rule(
        PrivacyScope::DesktopGitContext,
        "$.first",
        PrivacyAction::RemoveField,
    );
    grouped.steps.extend([
        super::step(
            PrivacyScope::RequestBody,
            "$.input[0]",
            PrivacyAction::RemoveField,
        ),
        super::step(
            PrivacyScope::DesktopGitContext,
            "$.last",
            PrivacyAction::RemoveField,
        ),
    ]);
    let output = preview(sample(
        vec![grouped],
        json!({"input":[
            git_item(json!({"first":1})), git_item(json!({"first":1,"last":2,"keep":true}))
        ]}),
    ))
    .unwrap();
    assert_eq!(output.outcomes.len(), 1);
    assert_eq!(output.outcomes[0].matches, 4);
    assert_eq!(
        output.body,
        json!({"input":[git_item(json!({"keep":true}))]})
    );
}

#[test]
fn failed_aggregate_discards_context_index_before_next_rule() {
    let mut grouped = rule(
        PrivacyScope::DesktopGitContext,
        "$.first",
        PrivacyAction::RemoveField,
    );
    grouped.steps.extend([
        super::step(
            PrivacyScope::RequestBody,
            "$.input[0]",
            PrivacyAction::RemoveField,
        ),
        super::step(
            PrivacyScope::DesktopGitContext,
            "$.last",
            PrivacyAction::RegexReplace,
        ),
    ]);
    grouped.steps[2].pattern = Some("private".into());
    let mut last = rule(
        PrivacyScope::DesktopGitContext,
        "$.last",
        PrivacyAction::RemoveField,
    );
    last.id = "last".into();
    let mut request = sample(
        vec![grouped, last],
        json!({"input":[
            git_item(json!({"first":1,"last":1})), git_item(json!({"first":2,"last":2}))
        ]}),
    );
    request.policy.on_error = PrivacyFailureMode::SkipRule;
    let output = preview(request).unwrap();
    assert_eq!(output.outcomes[0].status, "skipped");
    assert_eq!(output.outcomes[1].matches, 2);
    assert_eq!(
        output.body,
        json!({"input":[git_item(json!({"first":1})),git_item(json!({"first":2}))]})
    );
}

#[test]
fn cached_candidates_recheck_context_wrapper_after_text_replacement() {
    let mut first = rule(
        PrivacyScope::EnvironmentText,
        "$",
        PrivacyAction::RegexReplace,
    );
    first.steps[0].pattern = Some("<environment_context>".into());
    first.steps[0].replacement = "<environment_context note=\"test\">".into();
    let mut last = rule(
        PrivacyScope::EnvironmentText,
        "$",
        PrivacyAction::RegexReplace,
    );
    last.id = "last".into();
    last.steps[0].pattern = Some("private".into());
    last.steps[0].replacement = "public".into();
    let output = preview(sample(
        vec![first, last],
        json!({"input":[{"role":"user","content":[
            {"type":"input_text","text":"<environment_context>private</environment_context>"}
        ]}]}),
    ))
    .unwrap();
    assert_eq!(output.outcomes[0].status, "applied");
    assert_eq!(output.outcomes[1].status, "unmatched");
    assert!(
        output.body["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("private")
    );
}

#[test]
fn large_images_do_not_limit_metadata_reencoding_or_copy_unrelated_values() {
    let mut remove = rule(
        PrivacyScope::TurnMetadata,
        "$.secret",
        PrivacyAction::RemoveField,
    );
    remove.id = "remove".into();
    let mut delete = rule(
        PrivacyScope::RequestBody,
        "$.input[*].private",
        PrivacyAction::RemoveField,
    );
    delete.id = "delete".into();
    let mut last = rule(
        PrivacyScope::RequestHeader,
        "x-remove",
        PrivacyAction::RemoveField,
    );
    last.id = "last".into();
    let compiled = compile(&policy(vec![remove, delete, last])).unwrap();
    let mut body = json!({"turnMetadata":json!({"secret":true,"keep":"界".repeat(100)}).to_string(),
        "input":[{"first":1,"private":true,"last":2},{"private":null, "content":[]} ]});
    body["input"][1]["content"] = Value::Array(
        (0..4)
            .map(|_| {
                json!({
                    "type":"input_image","image_url":"A".repeat(9 * 1024 * 1024)
                })
            })
            .collect(),
    );
    let original = body["turnMetadata"].clone();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-remove", "test".parse().unwrap());
    let allocations = allocation_counter::measure(|| {
        let mut restore = None;
        let outcomes = compiled
            .apply_projected(&mut body, &mut headers, None, &|| false, &mut restore)
            .unwrap();
        assert!(outcomes.iter().all(|outcome| outcome.status == "applied"));
        assert!(headers.is_empty());
        assert_eq!(outcomes[1].matches, 2);
        let metadata: Value = serde_json::from_str(body["turnMetadata"].as_str().unwrap()).unwrap();
        assert_eq!(metadata, json!({"keep":"界".repeat(100)}));
        assert_eq!(body["input"][0], json!({"first":1,"last":2}));
        assert!(body["input"][1].get("private").is_none());
        restore.unwrap()(&mut body);
    });
    assert!(
        allocations.bytes_max < 1024 * 1024,
        "copied untouched images"
    );
    assert_eq!(body["turnMetadata"], original);
    assert_eq!(
        body["input"][0].to_string(),
        r#"{"first":1,"private":true,"last":2}"#
    );
    assert_eq!(body["input"][1].get("private"), Some(&Value::Null));
    assert_eq!(
        body["input"][1]["content"][3]["image_url"]
            .as_str()
            .unwrap()
            .len(),
        9 * 1024 * 1024
    );
}

#[test]
fn many_bounded_replacements_can_add_more_than_32_mib_and_restore_the_original() {
    let mut expand = rule(
        PrivacyScope::RequestBody,
        "$.items[*]",
        PrivacyAction::RegexReplace,
    );
    expand.steps[0].pattern = Some("a".into());
    expand.steps[0].replacement = "b".repeat(4096);
    let compiled = compile(&policy(vec![expand])).unwrap();
    let mut body = json!({"items":vec!["a".repeat(240);35]});
    let original = body.clone();
    let mut restore = None;
    let outcomes = compiled
        .apply_projected(
            &mut body,
            &mut Default::default(),
            None,
            &|| false,
            &mut restore,
        )
        .unwrap();
    assert_eq!(outcomes[0].matches, 35 * 240);
    let items = body["items"].as_array().unwrap();
    let expected = "b".repeat(240 * 4096);
    assert!(
        items
            .iter()
            .all(|item| item.as_str() == Some(expected.as_str()))
    );
    assert!(items.len() * (expected.len() - 240) > 32 * 1024 * 1024);
    restore.unwrap()(&mut body);
    assert_eq!(body, original);
}

#[test]
fn input_text_and_preview_limits_still_reject_oversized_targets() {
    let mut remove = rule(
        PrivacyScope::RequestBody,
        "$.text",
        PrivacyAction::RemoveField,
    );
    remove.steps[0].pattern = Some("^secret".into());
    let sample = sample(vec![remove.clone()], json!({"text":"x".repeat(256 * 1024)}));
    assert_eq!(
        preview(sample).err().unwrap().reason,
        "预览样本最多 256 KiB"
    );
    for (length, steps) in [(1024 * 1024 + 1, 1), (1024 * 1024, 17)] {
        let mut body = json!({"text":"x".repeat(length)});
        let mut configured = remove.clone();
        configured.steps = vec![remove.steps[0].clone(); steps];
        let error = compile(&policy(vec![configured]))
            .unwrap()
            .apply(&mut body, &mut Default::default(), &mut None, None, &|| {
                false
            })
            .unwrap_err();
        assert_eq!(error.reason, "目标文本超出大小限制");
        assert_eq!(body["text"].as_str().unwrap().len(), length);
    }
}

#[test]
fn projection_restores_nested_changes_including_rejection_after_an_earlier_rule() {
    let mut edit = rule(
        PrivacyScope::RequestBody,
        "$.input[*].private",
        PrivacyAction::RemoveField,
    );
    edit.id = "edit".into();
    let mut rename = super::step(
        PrivacyScope::RequestBody,
        "$.input[*]",
        PrivacyAction::RenameKey,
    );
    rename.pattern = Some("^field$".into());
    rename.replacement = "public".into();
    edit.steps.push(rename);
    edit.steps.push(super::step(
        PrivacyScope::RequestBody,
        "$.input[0]",
        PrivacyAction::RemoveField,
    ));
    let original =
        json!({"input":[{"private":null,"field":1},{"field":2,"private":"x","extra":true}]});
    for reject in [false, true] {
        let mut rules = vec![edit.clone()];
        if reject {
            rules.push(rule(
                PrivacyScope::RequestBody,
                "$.input[0].public.bad",
                PrivacyAction::RemoveField,
            ));
        }
        let mut body = original.clone();
        let mut restore = None;
        let result = compile(&policy(rules)).unwrap().apply_projected(
            &mut body,
            &mut Default::default(),
            None,
            &|| false,
            &mut restore,
        );
        if reject {
            assert_eq!(result.unwrap_err().rule_index, 1);
        } else {
            assert_eq!(result.unwrap()[0].matches, 5);
            assert_eq!(body, json!({"input":[{"public":2,"extra":true}]}));
        }
        if let Some(restore) = restore {
            restore(&mut body);
        }
        assert_eq!(body.to_string(), original.to_string());
    }
}

#[test]
fn cancellation_after_staging_leaves_every_carrier_unchanged() {
    let config = policy(vec![rule(
        PrivacyScope::TurnMetadata,
        "$.secret",
        PrivacyAction::RemoveField,
    )]);
    let compiled = compile(&config).unwrap();
    let original =
        json!({"turnMetadata":{"secret":true},"client_metadata":{"turnMetadata":{"secret":true}}});
    // 覆盖每一个取消检查点，包括片段已暂存、尚未提交的最后一步
    let mut successful = false;
    for cancel_at in 1..64 {
        let mut body = original.clone();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-codex-turn-metadata",
            r#"{"secret":true}"#.parse().unwrap(),
        );
        let original_headers = headers.clone();
        let mut metadata = Some(r#"{"secret":true}"#.to_owned());
        let original_metadata = metadata.clone();
        let calls = std::cell::Cell::new(0);
        let result = compiled.apply(&mut body, &mut headers, &mut metadata, None, &|| {
            calls.set(calls.get() + 1);
            calls.get() >= cancel_at
        });
        match result {
            Err(error) => {
                assert_eq!(error.reason, "请求已取消或超时");
                assert_eq!(body, original);
                assert_eq!(headers, original_headers);
                assert_eq!(metadata, original_metadata);
            }
            Ok(outcomes) => {
                assert_eq!(outcomes[0].matches, 4);
                successful = true;
                break;
            }
        }
    }
    assert!(successful);
}

#[test]
fn targeted_body_steps_preserve_unrelated_large_inputs_and_escaped_keys() {
    let mut grouped = rule(
        PrivacyScope::RequestBody,
        r#"$["a/b~c"].items[0].private"#,
        PrivacyAction::RemoveField,
    );
    grouped.steps.push(super::step(
        PrivacyScope::RequestBody,
        "$.missing",
        PrivacyAction::RemoveField,
    ));
    let mut replace = super::step(
        PrivacyScope::RequestBody,
        r#"$["a/b~c"].items[0].label"#,
        PrivacyAction::SetValue,
    );
    replace.value = json!("visible");
    grouped.steps.push(replace);
    let compiled = compile(&policy(vec![grouped])).unwrap();
    assert!(!compiled.may_modify_fields(&["input", "tools", "instructions"]));
    assert!(compiled.may_modify_fields(&["a/b~c"]));
    let mut body = json!({
        "input":["x".repeat(2 * 1024 * 1024)],
        "a/b~c":{"items":[{"private":true, "label":"old", "extension":7}]}
    });
    let allocations = allocation_counter::measure(|| {
        let outcomes = compiled
            .apply(&mut body, &mut Default::default(), &mut None, None, &|| {
                false
            })
            .unwrap();
        assert_eq!(outcomes[0].matches, 2);
    });
    assert!(
        allocations.bytes_max < 1024 * 1024,
        "unrelated input was copied"
    );
    assert_eq!(body["input"][0].as_str().unwrap().len(), 2 * 1024 * 1024);
    assert_eq!(
        body["a/b~c"]["items"][0],
        json!({"label":"visible","extension":7})
    );
}

#[test]
fn targeted_body_rollback_restores_children_after_parent_removal_and_failure() {
    let mut grouped = rule(
        PrivacyScope::RequestBody,
        "$.input[0].secret",
        PrivacyAction::RemoveField,
    );
    grouped.steps.extend([
        super::step(
            PrivacyScope::RequestBody,
            "$.input[0]",
            PrivacyAction::RemoveField,
        ),
        super::step(
            PrivacyScope::RequestBody,
            "$.input[0].invalid",
            PrivacyAction::RemoveField,
        ),
    ]);
    let original = json!({"input":[{"secret":true,"public":1},42]});
    let mut request = sample(vec![grouped], original.clone());
    request.policy.on_error = PrivacyFailureMode::SkipRule;
    assert!(
        compile(&request.policy)
            .unwrap()
            .may_modify_fields(&["input"])
    );
    let result = preview(request).unwrap();
    assert_eq!(result.outcomes[0].status, "skipped");
    assert_eq!(result.body, original);
}
