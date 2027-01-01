//! 每日排班在内置选号、等待资格和会话绑定上的边界

use super::*;
use gateway_core::account::duty::{
    AccountSchedules, DailyShift, OffShiftSession, ScheduleDuty, SchedulePolicy, ShiftUsage,
    WeeklyQuotaProgress,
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
fn group_shifts_only_apply_to_members_visible_in_the_builtin_roster() {
    let group = AccountGroupId::new("grp_11111111111111111111111111111111").unwrap();
    let schedules = AccountSchedules {
        groups: BTreeMap::from([(group.as_str().to_owned(), Vec::new())]),
        ..AccountSchedules::default()
    };
    for (provider, expected) in [("openai", Some(ScheduleDuty::OffDuty)), ("p-team", None)] {
        let account = RuntimeAccount::new(
            ProviderKind::new(provider).unwrap(),
            BTreeSet::from([group.clone()]),
        );
        let id = ProviderAccountId::new(format!("acct_{provider}")).unwrap();
        assert_eq!(
            schedules.duty(&id, &account, std::time::UNIX_EPOCH, None),
            expected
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
    let usage = Some(ShiftUsage {
        observed_at: now.into(),
        used_percent: 100,
    });
    assert_eq!(schedules.duty(id, &account, now, usage), None);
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
        schedules.duty(id, &account, now, usage),
        Some(ScheduleDuty::QuotaReached)
    );
    schedules.policy.enabled = false;
    assert_eq!(schedules.duty(id, &account, now, usage), None);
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
        managed.signals.shift_usage = percent.map(|used_percent| ShiftUsage {
            observed_at: context.now.into(),
            used_percent,
        });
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
        let mut context = context.clone();
        context.mark_busy(managed.account.id().clone());
        assert_eq!(
            AccountSelector
                .wait_candidates(pool, &context)
                .contains(managed.account.id()),
            expected
        );
        assert!(AccountSelector.select(pool, &context).is_none());
    }
}

#[test]
fn scheduled_daily_share_resets_at_local_midnight_without_carrying_unused_quota() {
    let mut managed = candidate("acct_managed", 0, None);
    let id = managed.account.id().clone();
    let account = RuntimeAccount::new(managed.account.provider().clone(), BTreeSet::new());
    let schedules = AccountSchedules {
        timezone: "America/New_York".parse().unwrap(),
        accounts: BTreeMap::from([(id.as_str().to_owned(), vec![shift(0, 0)])]),
        policy: SchedulePolicy {
            early_finish: true,
            limit_percent: 25,
            ..Default::default()
        },
        ..Default::default()
    };
    let directory = RuntimeAccountDirectory::new(BTreeMap::from([(id.clone(), account.clone())]))
        .with_schedules(schedules.clone());
    let mut ctx = context(RotationStrategy::Smart);
    ctx.account_scope = Some(Arc::new(FrozenAccountScope::new(
        Arc::new(directory),
        ClientRoutingScope::AllAccounts,
    )));
    let start = "2026-03-08T05:00:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    let midnight = start + chrono::Duration::hours(23);
    for first in [10.0, 25.0, 8.3] {
        let mut progress = None;
        for (at, reading, allowed) in [
            (start, Some(0.0), true),
            (
                midnight - chrono::Duration::seconds(1),
                Some(first),
                first < 25.0,
            ),
            (midnight, None, true),
            (
                midnight + chrono::Duration::minutes(1),
                Some(first + 24.9),
                true,
            ),
            (
                midnight + chrono::Duration::minutes(2),
                Some(first + 25.0),
                false,
            ),
        ] {
            if let Some(used) = reading {
                progress = Some(WeeklyQuotaProgress::observe(
                    progress,
                    at,
                    used,
                    Some(start),
                    schedules.timezone,
                ));
            }
            ctx.now = at.into();
            managed.signals.shift_usage = progress.map(WeeklyQuotaProgress::usage);
            let pool = std::slice::from_ref(&managed);
            assert_eq!(
                schedules.duty(&id, &account, ctx.now, managed.signals.shift_usage),
                Some(if allowed {
                    ScheduleDuty::OnDuty
                } else {
                    ScheduleDuty::QuotaReached
                })
            );
            assert_eq!(AccountSelector.select(pool, &ctx).is_some(), allowed);
            let mut ctx = ctx.clone();
            ctx.mark_busy(id.clone());
            assert_eq!(
                AccountSelector.wait_candidates(pool, &ctx).contains(&id),
                allowed
            );
        }
    }
    // 排班在零点恢复不解除账号栏的独立暂停
    ctx.now = (midnight + chrono::Duration::days(1)).into();
    assert_eq!(
        schedules.duty(&id, &account, ctx.now, managed.signals.shift_usage),
        Some(ScheduleDuty::OnDuty)
    );
    managed.account = managed.account.with_quota_settings(
        serde_json::from_value(serde_json::json!({"codex:604800s":{"limitPercent":25}})).unwrap(),
        true,
    );
    assert!(AccountSelector.select(&[managed], &ctx).is_none());
}

#[test]
fn weekly_reset_does_not_refund_usage_from_the_same_day() {
    let at = "2026-06-01T01:00:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    let mut progress = None;
    for (minute, used, start, expected) in [
        (0, 51.5, None, 0),
        (1, 71.5, None, 20),
        (3, 4.9, Some(2), 24),
        (4, 5.0, Some(2), 25),
    ] {
        let time = |n| at + chrono::Duration::minutes(n);
        let next = WeeklyQuotaProgress::observe(
            progress,
            time(minute),
            used,
            start.map(time),
            Default::default(),
        );
        assert_eq!(next.usage().used_percent, expected);
        progress = Some(next);
    }
}
