//! 验证重放诊断的用量口径与账号归属

use gateway_admin::model::observability::{ReplayEvidence, ReplaySample};

fn sample(id: &str) -> ReplaySample {
    ReplaySample {
        id: id.to_owned(),
        outcome: "succeeded".to_owned(),
        account: None,
        input_tokens: Some(80),
        cached_input_tokens: None,
        sent_attempt: None,
    }
}

#[test]
fn account_change_requires_a_verified_replay_and_uses_the_recovered_account() {
    let mut chain = ReplayEvidence {
        failure: sample("failure"),
        reason: None,
        recovery: Some(sample("recovery")),
        before: Some(sample("parent")),
        first: None,
        next: None,
        comparison: Default::default(),
    };
    chain.before.as_mut().unwrap().account = Some("original".into());
    chain.recovery.as_mut().unwrap().account = Some("recovered".into());
    assert_eq!(chain.account_changed(), None);
    chain.first = Some(sample("first"));
    assert_eq!(chain.account_changed(), Some(true));
    chain.failure.account = Some("recovered".into());
    assert_eq!(chain.account_changed(), Some(false));
}

#[test]
fn uncached_input_distinguishes_missing_inconsistent_and_zero_counts() {
    let mut point = sample("before");
    for (cached, uncached) in [
        (None, None),
        (Some(90), None),
        (Some(0), Some(80)),
        (Some(80), Some(0)),
    ] {
        point.cached_input_tokens = cached;
        assert_eq!(point.uncached_input_tokens(), uncached);
    }
}
