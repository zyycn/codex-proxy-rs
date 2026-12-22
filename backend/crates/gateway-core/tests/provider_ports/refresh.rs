//! 对应生产职责的行为测试

use super::*;

#[test]
fn refresh_policy_requires_a_positive_margin() {
    let error = ProviderRefreshPolicy::try_new(
        Duration::ZERO,
        NonZeroU32::new(1).expect("positive concurrency"),
    )
    .expect_err("zero margin must fail");

    assert_eq!(error.kind(), ProviderStoreErrorKind::InvalidData);
}

#[test]
fn refresh_policy_marks_tokens_due_from_the_margin_through_expiry() {
    let policy = ProviderRefreshPolicy::try_new(
        Duration::from_secs(3_600),
        NonZeroU32::new(2).expect("positive concurrency"),
    )
    .expect("valid policy");
    let observed_at = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
    let boundary = observed_at + policy.margin();

    assert!(!policy.is_refresh_due(boundary + Duration::from_secs(1), observed_at));
    assert!(policy.is_refresh_due(boundary, observed_at));
    assert!(policy.is_refresh_due(observed_at - Duration::from_secs(1), observed_at));
}

#[test]
fn refresh_stagger_is_stable_and_bounded_by_the_margin() {
    let policy = ProviderRefreshPolicy::try_new(
        Duration::from_secs(300),
        NonZeroU32::new(1).expect("positive concurrency"),
    )
    .expect("valid policy");
    let account = ProviderAccountId::new("acct_stagger").expect("valid account");

    let first = policy.refresh_stagger(&account);
    for _ in 0..10 {
        assert_eq!(policy.refresh_stagger(&account), first);
    }
    assert!(first <= policy.margin());
    let widened = ProviderRefreshPolicy::try_new(
        Duration::from_secs(3_600),
        NonZeroU32::new(1).expect("positive concurrency"),
    )
    .expect("valid policy");
    assert!(widened.refresh_stagger(&account) <= widened.margin());
}

#[test]
fn refresh_stagger_should_spread_accounts_across_the_margin() {
    let policy = ProviderRefreshPolicy::try_new(
        Duration::from_secs(300),
        NonZeroU32::new(1).expect("positive concurrency"),
    )
    .expect("valid policy");
    let staggers = (0..64)
        .map(|index| {
            let account =
                ProviderAccountId::new(format!("acct_spread_{index}")).expect("valid account");
            let stagger = policy.refresh_stagger(&account);
            assert!(stagger <= policy.margin());
            stagger
        })
        .collect::<Vec<_>>();

    let distinct = staggers.iter().collect::<BTreeSet<_>>().len();
    assert!(
        distinct >= 24,
        "stagger values are too concentrated: {staggers:?}"
    );
}

#[test]
fn refresh_policy_staggered_due_matches_margin_plus_stagger() {
    let policy = ProviderRefreshPolicy::try_new(
        Duration::from_secs(300),
        NonZeroU32::new(2).expect("positive concurrency"),
    )
    .expect("valid policy");
    let observed_at = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);

    for index in 0..8 {
        let account =
            ProviderAccountId::new(format!("acct_boundary_{index}")).expect("valid account");
        let boundary = observed_at + policy.margin() + policy.refresh_stagger(&account);
        for (expires_at, due) in [
            (observed_at - Duration::from_secs(1), true),
            (observed_at + policy.margin(), true),
            (boundary, true),
            (boundary + Duration::from_secs(1), false),
            (
                observed_at + policy.margin() * 2 + Duration::from_secs(1),
                false,
            ),
        ] {
            assert_eq!(
                policy.is_refresh_due_staggered(&account, expires_at, observed_at),
                due,
                "account {index}, expires at {expires_at:?}"
            );
        }
    }
}
