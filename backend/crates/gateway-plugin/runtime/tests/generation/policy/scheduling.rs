//! 验证真实插件进程的候选过滤、繁忙投影与非法决定边界

use super::*;
use gateway_core::engine::policy::{AccountPolicyError, AccountScheduleOwnership};

#[tokio::test]
async fn only_a_matched_scheduler_refreshes_the_selection_time_after_delegation() {
    let marker = tempfile::NamedTempFile::new().unwrap();
    let mut scheduler = binding(
        SCHEDULER_CONTRIBUTION,
        "scheduling",
        0,
        PluginFailurePolicy::Reject,
    );
    scheduler.models.push("upstream-a".into());
    let (cache, runtime) = setup(vec![InstanceFixture {
        id: "scheduler",
        configuration: serde_json::json!({"schedule_marker": marker.path()}),
        bindings: vec![scheduler],
    }])
    .await;
    let generation = prepare(&runtime).await;
    let provider = ProviderKind::new("example").unwrap();
    let candidates = [candidate("acct_high", 100), candidate("acct_low", 10)];
    let parent = ExtensionCallScope::default()
        .extending("scheduler".into())
        .unwrap();
    for (model, extensions, matched) in [
        (None, ExtensionCallScope::default(), false),
        (Some("upstream-b"), ExtensionCallScope::default(), false),
        (Some("upstream-a"), parent, false),
        (Some("upstream-a"), ExtensionCallScope::default(), true),
    ] {
        let policy = policy_context(&runtime, generation.clone(), "req_schedule_scope")
            .with_extension_scope(extensions);
        let mut selection = selection_context();
        selection.now = SystemTime::UNIX_EPOCH;
        let selected = policy
            .select_account(
                NonZeroU32::MIN,
                &provider,
                model,
                &candidates,
                &mut selection,
                AccountScheduleOwnership::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected.candidate().account.id().as_str(), "acct_high");
        assert_eq!(selection.now > SystemTime::UNIX_EPOCH, matched);
    }
    let calls = marker_lines(marker.path(), 1).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["request"]["model"], "upstream-a");
    drop(generation);
    super::super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn undecodable_schedule_response_fails_only_the_current_call() {
    let starts = tempfile::NamedTempFile::new().unwrap();
    let (cache, runtime) = setup(vec![InstanceFixture {
        id: "scheduler",
        // 夹具优先选择第二个候选，只有一个候选时返回无法解码的决定
        configuration: serde_json::json!({
            "startup_marker": starts.path(),
            "schedule_pick_index": 1,
            "schedule_decision": {"decision": "invalid"},
        }),
        bindings: vec![binding(
            SCHEDULER_CONTRIBUTION,
            "scheduling",
            0,
            PluginFailurePolicy::Reject,
        )],
    }])
    .await;
    let generation = prepare(&runtime).await;
    let candidates = [candidate("acct_a", 100), candidate("acct_b", 100)];
    let provider = ProviderKind::new("example").unwrap();
    let first = policy_context(&runtime, generation.clone(), "req_invalid")
        .select_account(
            NonZeroU32::MIN,
            &provider,
            None,
            &candidates[..1],
            &mut selection_context(),
            Default::default(),
        )
        .await;
    assert!(matches!(first, Err(AccountPolicyError::Fault)));

    let next = policy_context(&runtime, generation.clone(), "req_valid")
        .select_account(
            NonZeroU32::MIN,
            &provider,
            None,
            &candidates,
            &mut selection_context(),
            Default::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.candidate().account.id().as_str(), "acct_b");
    assert_eq!(marker_lines(starts.path(), 1).await.len(), 1);
    drop(generation);
    super::super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn scheduler_delay_keeps_candidates_visible_but_unavailable_on_recheck() {
    let marker = tempfile::NamedTempFile::new().unwrap();
    let (cache, runtime) = setup(vec![InstanceFixture {
        id: "scheduler",
        configuration: serde_json::json!({
            "schedule_marker": marker.path(),
            "schedule_decision": {"decision":"delegate_delayed","delay_ms_by_account":{"acct_high":5000}},
        }),
        bindings: vec![binding(SCHEDULER_CONTRIBUTION, "scheduling", 0, PluginFailurePolicy::Reject)],
    }]).await;
    let generation = prepare(&runtime).await;
    let policy = policy_context(&runtime, generation.clone(), "req_delay");
    let candidates = [candidate("acct_high", 100), candidate("acct_low", 10)];
    let provider = ProviderKind::new("example").unwrap();
    for _ in 0..2 {
        let selected = policy
            .select_account(
                NonZeroU32::MIN,
                &provider,
                None,
                &candidates,
                &mut selection_context(),
                Default::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected.candidate().account.id().as_str(), "acct_low");
    }
    let calls = marker_lines(marker.path(), 2).await;
    assert_eq!(calls[0]["request"]["candidates"][0]["available"], true);
    assert_eq!(calls[1]["request"]["candidates"][0]["available"], false);
    assert_eq!(calls[1]["request"]["candidates"][1]["available"], true);
    drop(policy);
    drop(generation);
    super::super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn scheduler_filter_contract_covers_busy_candidates_and_rejects_out_of_scope_ids() {
    for (decision, expected) in [
        (
            serde_json::json!({"decision":"delegate_filtered","exclude_account_ids":["acct_high", "acct_high"]}),
            "acct_low",
        ),
        (
            serde_json::json!({"decision":"delegate_filtered","exclude_account_ids":["acct_high", "acct_low"]}),
            "filtered",
        ),
        (
            serde_json::json!({"decision":"delegate_filtered","exclude_account_ids":["acct_unknown"]}),
            "fault",
        ),
        (
            serde_json::json!({"decision":"pick","account_id":"acct_high"}),
            "fault",
        ),
    ] {
        let marker = tempfile::NamedTempFile::new().unwrap();
        let (cache, runtime) = setup(vec![InstanceFixture {
            id: "scheduler",
            configuration: serde_json::json!({"schedule_decision":decision, "schedule_marker": marker.path()}),
            bindings: vec![binding(SCHEDULER_CONTRIBUTION, "scheduling", 0, PluginFailurePolicy::Reject)],
        }]).await;
        let generation = prepare(&runtime).await;
        let policy = policy_context(&runtime, generation.clone(), "req_filter");
        let candidates = [candidate("acct_high", 100), candidate("acct_low", 10)];
        let mut selection = selection_context();
        selection
            .busy_accounts
            .insert(candidates[0].account.id().clone());
        selection.preferred_account = Some(candidates[0].account.id().clone());
        let result = policy
            .select_account(
                NonZeroU32::MIN,
                &ProviderKind::new("example").unwrap(),
                None,
                &candidates,
                &mut selection,
                AccountScheduleOwnership {
                    bound_account: Some(candidates[0].account.id()),
                    ..Default::default()
                },
            )
            .await;
        match expected {
            "filtered" => assert!(matches!(result, Err(AccountPolicyError::Filtered))),
            "fault" => assert!(matches!(result, Err(AccountPolicyError::Fault))),
            id => assert_eq!(
                result.unwrap().unwrap().candidate().account.id().as_str(),
                id
            ),
        }
        let request: serde_json::Value =
            serde_json::from_str(std::fs::read_to_string(marker.path()).unwrap().trim()).unwrap();
        assert_eq!(
            request["request"]["candidates"].as_array().unwrap().len(),
            2
        );
        let candidates = &request["request"]["candidates"];
        assert_eq!(candidates[0]["available"], false);
        assert_eq!(candidates[0]["session_bound"], true);
        assert_eq!(candidates[0]["role"], "preferred");
        assert_eq!(candidates[1]["available"], true);
        assert_eq!(candidates[1]["session_bound"], false);
        assert_eq!(candidates[1]["role"], "ordinary");
        drop(policy);
        drop(generation);
        super::super::wait_until_empty(cache.path()).await;
    }
}
