//! 验证真实插件进程的复合调度规则、候选投影与故障策略

use super::*;
use gateway_core::engine::policy::{AccountPolicyError, AccountScheduleOwnership};

#[tokio::test]
async fn scheduler_bindings_require_reject_on_failure() {
    use gateway_admin::ports::plugins::PluginPreparation;

    let (_cache, store, runtime) = super::super::setup_with_contributions(Contributions::from([
        crate::support::contribution(
            Capability::Scheduler,
            vec![Stage::Scheduling],
            vec![],
            vec![],
        ),
    ]))
    .await;
    let mut instance = store.snapshot.lock().unwrap().instances[0].clone();
    instance.bindings = vec![binding(
        SCHEDULER_CONTRIBUTION,
        "scheduling",
        0,
        PluginFailurePolicy::Reject,
    )];
    runtime.validate(instance.clone()).await.unwrap();
    instance.bindings[0].failure_policy = PluginFailurePolicy::Delegate;
    let Err(error) = runtime.validate(instance).await else {
        panic!("账号调度绑定不得允许故障委托");
    };
    assert_eq!(
        error.problem().type_uri,
        "/problems/runtime/reject-required"
    );
}

#[tokio::test]
async fn unavailable_scheduler_fails_only_requests_inside_its_scope() {
    let marker = tempfile::NamedTempFile::new().unwrap();
    let mut first = binding(
        SCHEDULER_CONTRIBUTION,
        "scheduling",
        0,
        PluginFailurePolicy::Reject,
    );
    let mut second = first.clone();
    first.models.push("protected".into());
    second.models.push("ordinary".into());
    let (cache, runtime) = setup(vec![
        InstanceFixture {
            id: "unavailable",
            configuration: serde_json::json!({"call_budgets_ms":"invalid"}),
            bindings: vec![first],
        },
        InstanceFixture {
            id: "second",
            configuration: serde_json::json!({
                "schedule_marker": marker.path(),
                "schedule_pick_index": 1
            }),
            bindings: vec![second],
        },
    ])
    .await;
    let generation = prepare(&runtime).await;
    let candidates = [candidate("acct_high", 100), candidate("acct_low", 10)];
    let provider = ProviderKind::new("example").unwrap();
    for model in ["protected", "ordinary"] {
        let selection = policy_context(&runtime, generation.clone(), "req_unavailable")
            .select_account(
                NonZeroU32::MIN,
                &provider,
                Some(model),
                &candidates,
                &mut selection_context(),
                Default::default(),
            )
            .await;
        if model == "protected" {
            assert!(matches!(selection, Err(AccountPolicyError::Fault)));
        } else {
            assert_eq!(
                selection
                    .unwrap()
                    .unwrap()
                    .candidate()
                    .account
                    .id()
                    .as_str(),
                "acct_low"
            );
        }
    }
    let calls = marker_lines(marker.path(), 1).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["request"]["model"], "ordinary");
    drop(generation);
    super::super::wait_until_empty(cache.path()).await;
}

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
async fn scheduler_errors_stop_selection_without_applying_partial_rules() {
    for mut configuration in [
        serde_json::json!({"schedule_fault": true}),
        serde_json::json!({"schedule_reply_payload": true}),
        serde_json::json!({"schedule_decision":{"decision":"delegate","rules":[],"exclude":["acct_high"]}}),
        serde_json::json!({"schedule_decision":{"decision":"delegate"}}),
        serde_json::json!({"schedule_decision":{"decision":"pick","account_id":"invalid"}}),
        serde_json::json!({"schedule_decision":{"decision":"delegate","rules":[
            {"action":"exclude","account_id":"acct_high"},
            {"action":"delay","account_id":"acct_low","delay_ms":0}
        ]}}),
        serde_json::json!({"schedule_decision":{"decision":"delegate","rules":[
            {"action":"exclude","account_id":"acct_high"},
            {"action":"score","account_id":"acct_low","score":101}
        ]}}),
        serde_json::json!({"schedule_decision":{"decision":"delegate","rules":[
            {"action":"delay","account_id":"acct_high","delay_ms":5000},
            {"action":"score","account_id":"acct_high","score":100}
        ]}}),
        serde_json::json!({
            "call_budgets_ms":{"scheduling":100},
            "schedule_delay_ms":500,
            "schedule_decision":{"decision":"reject"}
        }),
    ] {
        let marker = tempfile::NamedTempFile::new().unwrap();
        configuration["schedule_marker"] = serde_json::json!(marker.path());
        let (cache, runtime) = setup(vec![InstanceFixture {
            id: "scheduler",
            configuration,
            bindings: vec![binding(
                SCHEDULER_CONTRIBUTION,
                "scheduling",
                0,
                PluginFailurePolicy::Reject,
            )],
        }])
        .await;
        let generation = prepare(&runtime).await;
        let candidates = [candidate("acct_high", 100), candidate("acct_low", 10)];
        let mut selection = selection_context();
        let result = policy_context(&runtime, generation.clone(), "req_schedule_failure")
            .select_account(
                NonZeroU32::MIN,
                &ProviderKind::new("example").unwrap(),
                None,
                &candidates,
                &mut selection,
                Default::default(),
            )
            .await;
        assert!(matches!(result, Err(AccountPolicyError::Fault)));
        assert!(selection.excluded_accounts.is_empty());
        assert!(
            candidates
                .iter()
                .all(|c| selection.deferred_until(c.account.id()).is_none())
        );
        assert_eq!(marker_lines(marker.path(), 1).await.len(), 1);
        drop(generation);
        super::super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn scheduler_mixes_exclusion_and_delay_in_one_call_per_evaluation() {
    let marker = tempfile::NamedTempFile::new().unwrap();
    let (cache, runtime) = setup(vec![InstanceFixture {
        id: "scheduler",
        configuration: serde_json::json!({
            "schedule_marker": marker.path(),
            "schedule_by_signals": true,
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
    let policy = policy_context(&runtime, generation.clone(), "req_delay");
    let providers = ["openai", "xai", "antigravity"];
    for name in providers {
        let mut candidates = [
            provider_candidate(name, "acct_high", 100),
            provider_candidate(name, "acct_mid", 50),
            provider_candidate(name, "acct_low", 10),
        ];
        candidates[0].signals.failure_rate_basis_points = Some(5000);
        candidates[1].signals.first_output_latency_ms = Some(1000);
        let provider = ProviderKind::new(name).unwrap();
        for _ in 0..2 {
            let mut selection = selection_context();
            let selected = policy
                .select_account(
                    NonZeroU32::MIN,
                    &provider,
                    None,
                    &candidates,
                    &mut selection,
                    Default::default(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(selected.candidate().account.id().as_str(), "acct_low");
            assert!(
                selection
                    .excluded_accounts
                    .contains(candidates[0].account.id())
            );
            assert!(
                selection
                    .deferred_until(candidates[1].account.id())
                    .is_some()
            );
        }
    }
    let calls = marker_lines(marker.path(), 2 * providers.len()).await;
    assert_eq!(calls.len(), 2 * providers.len());
    for (name, [first, second]) in providers.iter().zip(calls.as_chunks::<2>().0) {
        assert_eq!(first["request"]["provider"], *name);
        assert_eq!(first["request"]["candidates"][1]["available"], true);
        let recheck = &second["request"]["candidates"];
        assert_eq!(recheck[0]["account_id"], "acct_high");
        assert_eq!(recheck[0]["available"], true);
        assert_eq!(recheck[1]["account_id"], "acct_mid");
        assert_eq!(recheck[1]["available"], false);
        assert_eq!(recheck[2]["available"], true);
    }
    drop(policy);
    drop(generation);
    super::super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn scheduler_scores_only_available_accounts_after_exclusion_and_delay_for_each_provider() {
    let marker = tempfile::NamedTempFile::new().unwrap();
    let (cache, runtime) = setup(vec![InstanceFixture {
        id: "scheduler",
        configuration: serde_json::json!({
            "schedule_marker": marker.path(),
            "schedule_decision":{"decision":"delegate","rules":[
                {"action":"exclude","account_id":"acct_exclude"},
                {"action":"delay","account_id":"acct_delay","delay_ms":5000},
                {"action":"score","account_id":"acct_low","score":100}
            ]}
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
    let policy = policy_context(&runtime, generation.clone(), "req_score");
    let providers = ["openai", "xai", "antigravity"];
    for name in providers {
        let candidates = [
            provider_candidate(name, "acct_exclude", 100),
            provider_candidate(name, "acct_delay", 90),
            provider_candidate(name, "acct_high", 80),
            provider_candidate(name, "acct_low", 10),
        ];
        let provider = ProviderKind::new(name).unwrap();
        for (busy, expected) in [(false, "acct_low"), (true, "acct_high")] {
            let mut selection = selection_context();
            if busy {
                selection.mark_busy(candidates[3].account.id().clone());
            }
            let selected = policy
                .select_account(
                    NonZeroU32::MIN,
                    &provider,
                    None,
                    &candidates,
                    &mut selection,
                    Default::default(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(selected.candidate().account.id().as_str(), expected);
            assert!(!selected.is_policy_choice());
        }
    }
    let calls = marker_lines(marker.path(), 2 * providers.len()).await;
    assert_eq!(calls.len(), 2 * providers.len());
    for [first, second] in calls.as_chunks::<2>().0 {
        assert_eq!(first["request"]["candidates"][3]["available"], true);
        assert_eq!(second["request"]["candidates"][3]["available"], false);
    }
    drop(policy);
    drop(generation);
    super::super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn scheduler_filter_contract_covers_busy_candidates_and_rejects_out_of_scope_ids() {
    for (decision, expected) in [
        (
            serde_json::json!({"decision":"delegate","rules":[{"action":"exclude","account_id":"acct_high"}]}),
            "acct_low",
        ),
        (
            serde_json::json!({"decision":"delegate","rules":[
                {"action":"exclude","account_id":"acct_high"},
                {"action":"exclude","account_id":"acct_low"}
            ]}),
            "filtered",
        ),
        (
            serde_json::json!({"decision":"delegate","rules":[
                {"action":"delay","account_id":"acct_low","delay_ms":250},
                {"action":"exclude","account_id":"acct_low"}
            ]}),
            "fault",
        ),
        (
            serde_json::json!({"decision":"delegate","rules":[{"action":"exclude","account_id":"acct_unknown"}]}),
            "fault",
        ),
        (
            serde_json::json!({"decision":"pick","account_id":"acct_high"}),
            "fault",
        ),
        (serde_json::json!({"decision":"reject"}), "rejected"),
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
        selection.mark_busy(candidates[0].account.id().clone());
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
            "rejected" => assert!(matches!(result, Err(AccountPolicyError::Rejected))),
            id => {
                assert_eq!(
                    result.unwrap().unwrap().candidate().account.id().as_str(),
                    id
                );
                assert!(
                    selection
                        .excluded_accounts
                        .contains(candidates[0].account.id())
                );
            }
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
