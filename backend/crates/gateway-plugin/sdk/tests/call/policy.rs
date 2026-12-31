//! 验证插件路由和账号调度决策的类型合同与附加字段透传边界

use std::num::NonZeroU32;

use gateway_plugin_sdk::call::policy::{
    AccountScheduleCandidate, AccountScheduleDecision, AccountScheduleRequest, AccountScheduleRole,
    AccountScheduleRule, ModelRouteDecision, ModelRouteRequest, PolicyHeader,
};
use serde_json::json;

#[test]
fn route_and_schedule_requests_round_trip_and_preserve_decision_shapes() {
    let route = ModelRouteRequest {
        request_id: "req_policy".into(),
        operation: "generate".into(),
        protocol: "openai".into(),
        model: "public-model".into(),
        available_providers: vec!["openai".into()],
        headers: vec![PolicyHeader {
            name: "x-feature".into(),
            value_base64: "b24=".into(),
        }],
    };
    assert_eq!(
        serde_json::from_value::<ModelRouteRequest>(serde_json::to_value(&route).unwrap()).unwrap(),
        route
    );
    assert_eq!(
        serde_json::to_value(ModelRouteDecision::Route {
            provider: Some("openai".into()),
            model: None,
        })
        .unwrap(),
        json!({"decision":"route","provider":"openai"})
    );
    assert_eq!(
        serde_json::from_value::<ModelRouteDecision>(
            json!({"decision":"route","provider":"openai","unexpected":true})
        )
        .unwrap(),
        ModelRouteDecision::Route {
            provider: Some("openai".into()),
            model: None,
        }
    );

    let schedule = AccountScheduleRequest {
        request_id: "req_policy".into(),
        attempt_index: 2,
        provider: "openai".into(),
        model: Some("gpt-5".into()),
        candidates: vec![AccountScheduleCandidate {
            account_id: "acct_candidate".into(),
            session_bound: true,
            role: AccountScheduleRole::Preferred,
            available: true,
            weight: 10,
            in_flight: 1,
            maximum_concurrency: 4,
            last_started_at_ms: None,
            quota_reset_at_ms: None,
            quota_remaining_rank: Some(9_000),
            failure_rate_basis_points: None,
            first_output_latency_ms: Some(20),
        }],
    };
    assert_eq!(
        serde_json::from_value::<AccountScheduleRequest>(serde_json::to_value(&schedule).unwrap())
            .unwrap(),
        schedule
    );
    assert_eq!(
        serde_json::to_value(AccountScheduleDecision::Pick {
            account_id: "acct_candidate".into(),
        })
        .unwrap(),
        json!({"decision":"pick","account_id":"acct_candidate"})
    );
}

#[test]
fn delegation_preserves_mixed_rules_and_accepts_an_empty_list() {
    let decision = AccountScheduleDecision::Delegate {
        rules: vec![
            AccountScheduleRule::Exclude {
                account_id: "acct_a".into(),
            },
            AccountScheduleRule::Delay {
                account_id: "acct_b".into(),
                delay_ms: NonZeroU32::new(250).unwrap(),
            },
            AccountScheduleRule::Delay {
                account_id: "acct_c".into(),
                delay_ms: NonZeroU32::MAX,
            },
            AccountScheduleRule::Score {
                account_id: "acct_d".into(),
                score: 0,
            },
            AccountScheduleRule::Score {
                account_id: "acct_e".into(),
                score: 100,
            },
        ],
    };
    let wire = json!({"decision":"delegate","rules":[
        {"account_id":"acct_a","action":"exclude"},
        {"account_id":"acct_b","action":"delay","delay_ms":250},
        {"account_id":"acct_c","action":"delay","delay_ms":4294967295_u32},
        {"account_id":"acct_d","action":"score","score":0},
        {"account_id":"acct_e","action":"score","score":100},
    ]});
    assert_eq!(serde_json::to_value(&decision).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<AccountScheduleDecision>(wire).unwrap(),
        decision
    );
    assert_eq!(
        serde_json::from_value::<AccountScheduleDecision>(
            json!({"decision":"delegate","rules":[]})
        )
        .unwrap(),
        AccountScheduleDecision::Delegate { rules: vec![] }
    );
}

#[test]
fn delegation_requires_an_array_of_complete_rules() {
    for invalid in [
        json!({"decision":"delegate"}),
        json!({"decision":"delegate","rules":[],"unexpected":true}),
        json!({"decision":"pick","account_id":"acct_a","rules":[]}),
        json!({"decision":"delegate","rules":[{"account_id":"acct_a","action":"exclude","delay_ms":100}]}),
        json!({"decision":"delegate","rules":null}),
        json!({"decision":"delegate","rules":{}}),
        json!({"decision":"delegate","rules":[{"account_id":"acct_a","action":"unknown"}]}),
        json!({"decision":"delegate","rules":[{"account_id":"acct_a","action":"delay"}]}),
        json!({"decision":"delegate","rules":[{"account_id":"acct_a","action":"score"}]}),
        json!({"decision":"delegate","rules":[{"account_id":"acct_a","action":"score","score":1,"delay_ms":100}]}),
        json!({"decision":"delegate","rules":[{"action":"exclude"}]}),
        json!({"decision":"delegate","rules":[{"account_id":1,"action":"exclude"}]}),
    ] {
        assert!(serde_json::from_value::<AccountScheduleDecision>(invalid).is_err());
    }
}

#[test]
fn score_requires_an_integer_between_zero_and_one_hundred() {
    for score in [json!(-1), json!(0.5), json!(101), json!(256), json!("10")] {
        let wire = json!({"decision":"delegate","rules":[
            {"account_id":"acct_a","action":"score","score":score}
        ]});
        assert!(serde_json::from_value::<AccountScheduleDecision>(wire).is_err());
    }
}

#[test]
fn delay_requires_positive_integer_milliseconds() {
    for delay in [
        json!(0),
        json!(-1),
        json!(0.5),
        json!(4294967296_u64),
        json!("10"),
    ] {
        let wire = json!({"decision":"delegate","rules":[
            {"account_id":"acct_a","action":"exclude"},
            {"account_id":"acct_b","action":"delay","delay_ms":delay},
        ]});
        assert!(serde_json::from_value::<AccountScheduleDecision>(wire).is_err());
    }
}
