//! 每日排班在内置选号、等待资格和会话绑定上的边界

use super::*;
use gateway_core::account::duty::{
    AccountSchedules, DailyShift, OffShiftSession, ScheduleDuty, SchedulePolicy,
};
use gateway_core::routing::AccountGroupId;

fn shift(start: u16, end: u16) -> DailyShift {
    DailyShift {
        id: "shift".into(),
        start,
        end,
    }
}

#[test]
fn daily_schedule_combines_memberships_and_preserves_default_pool() {
    let group = AccountGroupId::new("grp_11111111111111111111111111111111").unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    let managed = candidate("acct_managed", 0, None);
    let unmanaged = candidate("acct_unmanaged", 0, None);
    let mut schedules = AccountSchedules::default();
    schedules
        .accounts
        .insert("acct_managed".into(), vec![shift(540, 1020)]);
    schedules
        .groups
        .insert(group.as_str().into(), vec![shift(1290, 405)]);
    let directory = RuntimeAccountDirectory::new(BTreeMap::from([
        (
            managed.account.id().clone(),
            RuntimeAccount::new(provider.clone(), BTreeSet::from([group])),
        ),
        (
            unmanaged.account.id().clone(),
            RuntimeAccount::new(provider, BTreeSet::new()),
        ),
    ]))
    .with_schedules(schedules);
    let mut context = context(RotationStrategy::Smart);
    context.account_scope = Some(Arc::new(FrozenAccountScope::new(
        Arc::new(directory),
        ClientRoutingScope::AllAccounts,
    )));
    for (minute, expected) in [
        (0, true),
        (404, true),
        (405, false),
        (539, false),
        (540, true),
        (1019, true),
        (1020, false),
        (1290, true),
    ] {
        context.now =
            std::time::UNIX_EPOCH + Duration::from_secs(((minute + 1440 - 480) % 1440) * 60);
        assert_eq!(
            AccountSelector
                .select(std::slice::from_ref(&managed), &context)
                .is_some(),
            expected
        );
        assert!(
            AccountSelector
                .select(std::slice::from_ref(&unmanaged), &context)
                .is_some()
        );
    }
}

#[test]
fn shifts_follow_the_deployment_zone_across_daylight_saving_time() {
    let managed = candidate("acct_managed", 0, None);
    let account = RuntimeAccount::new(managed.account.provider().clone(), BTreeSet::new());
    let id = managed.account.id();
    let schedules = AccountSchedules {
        timezone: "America/New_York".parse().unwrap(),
        accounts: BTreeMap::from([(id.as_str().to_owned(), vec![shift(60, 120)])]),
        ..Default::default()
    };
    for (instant, expected) in [
        ("2026-03-08T06:59:00Z", true),
        ("2026-03-08T07:00:00Z", false),
        ("2026-11-01T05:30:00Z", true),
        ("2026-11-01T06:30:00Z", true),
        ("2026-11-01T07:00:00Z", false),
    ] {
        let now = instant.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
        assert_eq!(
            schedules.duty(id, &account, now.into(), None),
            Some(if expected {
                ScheduleDuty::OnDuty
            } else {
                ScheduleDuty::OffDuty
            })
        );
    }
}

#[test]
fn disabled_schedule_bypasses_empty_shifts_and_quota_without_removing_them() {
    let managed = candidate("acct_managed", 0, None);
    let account = RuntimeAccount::new(managed.account.provider().clone(), BTreeSet::new());
    let id = managed.account.id();
    let mut schedules = AccountSchedules {
        accounts: BTreeMap::from([(id.as_str().to_owned(), vec![])]),
        policy: SchedulePolicy {
            enabled: false,
            early_finish: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let now = std::time::UNIX_EPOCH;
    assert_eq!(schedules.duty(id, &account, now, Some(100)), None);
    schedules.policy.enabled = true;
    assert_eq!(
        schedules.duty(id, &account, now, None),
        Some(ScheduleDuty::OffDuty)
    );
    schedules
        .accounts
        .get_mut(id.as_str())
        .unwrap()
        .push(shift(0, 0));
    assert_eq!(
        schedules.duty(id, &account, now, Some(100)),
        Some(ScheduleDuty::QuotaReached)
    );
    schedules.policy.enabled = false;
    assert_eq!(schedules.duty(id, &account, now, Some(100)), None);
}

#[test]
fn weekly_quota_and_empty_members_respect_off_shift_session_policy() {
    let mut managed = candidate("acct_managed", 0, None);
    let mut context = context(RotationStrategy::Smart);
    let default_session = SchedulePolicy::default().off_shift_session;
    for (shifts, percent, bound, session_policy, expected) in [
        (vec![], None, false, default_session, false),
        (vec![], None, true, default_session, true),
        (vec![], None, true, OffShiftSession::Rebind, false),
        (
            vec![shift(0, 0)],
            None,
            false,
            OffShiftSession::Rebind,
            true,
        ),
        (
            vec![shift(0, 0)],
            Some(79),
            false,
            OffShiftSession::Rebind,
            true,
        ),
        (
            vec![shift(0, 0)],
            Some(80),
            false,
            OffShiftSession::Keep,
            false,
        ),
        (
            vec![shift(0, 0)],
            Some(99),
            true,
            OffShiftSession::Keep,
            true,
        ),
        (
            vec![shift(0, 0)],
            Some(80),
            true,
            OffShiftSession::Rebind,
            false,
        ),
    ] {
        managed.signals.weekly_used_percent = percent;
        context.bound_session_account = bound.then(|| managed.account.id().clone());
        let retained = bound
            && session_policy == OffShiftSession::Keep
            && (shifts.is_empty() || percent.is_some_and(|p| p >= 80));
        let schedules = AccountSchedules {
            timezone: Default::default(),
            accounts: BTreeMap::from([("acct_managed".into(), shifts)]),
            groups: Default::default(),
            policy: SchedulePolicy {
                enabled: true,
                off_shift_session: session_policy,
                early_finish: true,
                limit_percent: 80,
            },
        };
        let directory = RuntimeAccountDirectory::new(BTreeMap::from([(
            managed.account.id().clone(),
            RuntimeAccount::new(managed.account.provider().clone(), BTreeSet::new()),
        )]))
        .with_schedules(schedules);
        context.account_scope = Some(Arc::new(FrozenAccountScope::new(
            Arc::new(directory),
            ClientRoutingScope::AllAccounts,
        )));
        let pool = std::slice::from_ref(&managed);
        context.preferred_account = None;
        context.preferred_account_overrides_weight = false;
        context.prefer_retained_shift_owner(pool);
        assert_eq!(
            context.preferred_account.as_ref() == Some(managed.account.id()),
            retained
        );
        assert_eq!(context.preferred_account_overrides_weight, retained);
        assert_eq!(AccountSelector.select(pool, &context).is_some(), expected);
        context.busy_accounts.insert(managed.account.id().clone());
        assert_eq!(
            AccountSelector
                .wait_candidates(pool, &context)
                .contains(managed.account.id()),
            expected
        );
        assert!(AccountSelector.select(pool, &context).is_none());
        context.busy_accounts.clear();
    }
}
