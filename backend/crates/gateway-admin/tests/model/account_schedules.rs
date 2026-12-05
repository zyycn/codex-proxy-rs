//! 排班分钟采样在部署时区的跳时和重复时刻重新对齐

use chrono::{DateTime, TimeDelta, Utc};
use gateway_admin::model::account_schedules::ScheduleClock;

#[test]
fn clock_expires_at_both_dst_boundaries() {
    let zone = "America/New_York".parse().unwrap();
    for (sample, before, after) in [
        ("2026-03-08T06:59:44.500Z", 119, 180),
        ("2026-11-01T05:59:44.500Z", 119, 60),
    ] {
        let at: DateTime<Utc> = sample.parse().unwrap();
        let clock = ScheduleClock::at(at, zone);
        assert_eq!(clock.minute, before);
        assert_eq!(clock.valid_for_millis, 15_500);
        let next = ScheduleClock::at(at + TimeDelta::milliseconds(clock.valid_for_millis), zone);
        assert_eq!(next.minute, after);
        assert_eq!(next.valid_for_millis, 86_400_000);
    }
}
