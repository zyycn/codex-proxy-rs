//! 验证近期负载的模型隔离、滑动过期、延迟确认与并发计数

use std::time::{Duration, Instant};

use gateway_core::account::{AccountFeedbackStats, ProviderAccountId};
use gateway_core::identity::ProviderKind;

#[test]
fn recent_requests_expire_by_start_time_and_isolate_accounts_models_and_providers() {
    let stats = AccountFeedbackStats::default();
    let provider = ProviderKind::new("openai").unwrap();
    let other_provider = ProviderKind::new("xai").unwrap();
    let account = ProviderAccountId::new("acct_recent").unwrap();
    let other_account = ProviderAccountId::new("acct_other").unwrap();
    let start = Instant::now();
    for offset in [0, 30, 59] {
        let now = start + Duration::from_secs(offset);
        stats.record_request_at(&provider, &account, "model-a", now, now);
    }
    let now = start + Duration::from_secs(59);
    assert_eq!(
        stats.recent_requests_at(&provider, &account, Some("model-a"), now),
        3
    );
    for (provider, account, model) in [
        (&provider, &other_account, Some("model-a")),
        (&other_provider, &account, Some("model-a")),
        (&provider, &account, Some("model-b")),
        (&provider, &account, None),
    ] {
        assert_eq!(stats.recent_requests_at(provider, account, model, now), 0);
    }
    let now = start + Duration::from_secs(60);
    assert_eq!(
        stats.recent_requests_at(&provider, &account, Some("model-a"), now),
        2
    );
    // 响应晚到时仍落在开始时的桶，已经过期的请求不重新进入窗口
    stats.record_request_at(&provider, &account, "model-a", start, now);
    stats.record_request_at(
        &provider,
        &account,
        "model-a",
        start + Duration::from_secs(30),
        now,
    );
    assert_eq!(
        stats.recent_requests_at(&provider, &account, Some("model-a"), now),
        3
    );
    let now = start + Duration::from_secs(90);
    assert_eq!(
        stats.recent_requests_at(&provider, &account, Some("model-a"), now),
        1
    );
    let now = start + Duration::from_secs(120);
    assert_eq!(
        stats.recent_requests_at(&provider, &account, Some("model-a"), now),
        0
    );
    stats.record_request_at(&provider, &account, "model-a", now, now);
    assert_eq!(
        stats.recent_requests_at(&provider, &account, Some("model-a"), now),
        1
    );
    assert_eq!(
        AccountFeedbackStats::default().recent_requests(&provider, &account, Some("model-a")),
        0
    );
}

#[test]
fn concurrent_requests_are_counted_once_per_record() {
    let stats = AccountFeedbackStats::default();
    let provider = ProviderKind::new("openai").unwrap();
    let account = ProviderAccountId::new("acct_recent").unwrap();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..1000 {
                    let now = Instant::now();
                    stats.record_request_at(&provider, &account, "model", now, now);
                }
            });
        }
    });
    assert_eq!(
        stats.recent_requests(&provider, &account, Some("model")),
        8000
    );
}

#[test]
fn snapshot_restores_only_live_buckets_and_preserves_expiration_after_downtime() {
    let stats = AccountFeedbackStats::default();
    let provider = ProviderKind::new("openai").unwrap();
    let account = ProviderAccountId::new("acct_restart").unwrap();
    let start = Instant::now();
    let wall_start = std::time::SystemTime::now();
    // 第一个模型在快照前清理，第二个模型的首个秒桶在停机期间过期
    for (offset, model) in [
        (0, "expired"),
        (15, "model"),
        (30, "model"),
        (45, "other"),
        (59, "model"),
    ] {
        let now = start + Duration::from_secs(offset);
        stats.record_request_at(&provider, &account, model, now, now);
    }
    let snapshot = stats.snapshot_recent_requests_at(
        start + Duration::from_secs(60),
        wall_start + Duration::from_secs(60),
    );
    let bytes = serde_json::to_vec(&snapshot).unwrap();
    let snapshot = serde_json::from_slice(&bytes).unwrap();
    let restored = AccountFeedbackStats::default();
    restored
        .restore_recent_requests_at(
            snapshot,
            start + Duration::from_secs(79),
            wall_start + Duration::from_secs(79),
        )
        .unwrap();
    for (offset, expected) in [
        (79, [2, 1, 0]),
        (91, [1, 1, 0]),
        (105, [1, 0, 0]),
        (120, [0; 3]),
    ] {
        let now = start + Duration::from_secs(offset);
        let counts = ["model", "other", "expired"]
            .map(|model| restored.recent_requests_at(&provider, &account, Some(model), now));
        assert_eq!(counts, expected, "at {offset}s");
    }
}

#[test]
fn stale_snapshots_and_backward_wall_clock_start_with_an_empty_window() {
    let stats = AccountFeedbackStats::default();
    let provider = ProviderKind::new("openai").unwrap();
    let account = ProviderAccountId::new("acct_restart").unwrap();
    let now = Instant::now();
    let wall_now = std::time::SystemTime::now();
    stats.record_request_at(&provider, &account, "model", now, now);
    let snapshot = stats.snapshot_recent_requests_at(now, wall_now);
    for wall_restart in [
        wall_now + Duration::from_secs(60),
        wall_now - Duration::from_secs(1),
    ] {
        let restored = AccountFeedbackStats::default();
        restored
            .restore_recent_requests_at(snapshot.clone(), now, wall_restart)
            .unwrap();
        assert_eq!(
            restored.recent_requests_at(&provider, &account, Some("model"), now),
            0
        );
    }
}

#[test]
fn invalid_snapshot_does_not_partially_replace_live_counts() {
    let source = AccountFeedbackStats::default();
    let live = AccountFeedbackStats::default();
    let provider = ProviderKind::new("openai").unwrap();
    let account = ProviderAccountId::new("acct_restart").unwrap();
    let now = Instant::now();
    let wall_now = std::time::SystemTime::now();
    for _ in 0..2 {
        source.record_request_at(&provider, &account, "model", now, now);
    }
    live.record_request_at(&provider, &account, "model", now, now);
    let mut value =
        serde_json::to_value(source.snapshot_recent_requests_at(now, wall_now)).unwrap();
    let windows = value["windows"].as_array_mut().unwrap();
    let mut invalid = windows[0].clone();
    invalid["account"] = serde_json::json!("");
    windows.push(invalid);
    let snapshot = serde_json::from_value(value).unwrap();
    assert!(
        live.restore_recent_requests_at(snapshot, now, wall_now)
            .is_err()
    );
    assert_eq!(
        live.recent_requests_at(&provider, &account, Some("model"), now),
        1,
    );
}
