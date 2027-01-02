//! 验证按组限额、跨触发源去重与普通请求的预热抑制

use super::service::{two_group_quota, two_groups};
use crate::support::Fixture;
use chrono::{TimeDelta, Utc};
use gateway_core::account::{OpaqueProviderData, ProviderAccount, QuotaObservation};
use serde_json::json;
use std::time::Duration;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

async fn prepared(
    settings: serde_json::Value,
) -> (MockServer, Fixture, ProviderAccount, QuotaObservation) {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    two_groups(&server, Duration::ZERO).await;
    let f = Fixture::new(&server.uri());
    let entry = f.store.primary();
    let account = entry
        .loaded
        .lock()
        .unwrap()
        .account
        .clone()
        .with_auto_use_quota_credits(true)
        .with_quota_settings(serde_json::from_value(settings).unwrap(), false);
    entry.loaded.lock().unwrap().account = account.clone();
    f.quota.refresh(account.id()).await.unwrap();
    let observation = entry.quota.lock().unwrap().clone().unwrap();
    let account = entry.loaded.lock().unwrap().account.clone();
    (server, f, account, observation)
}

#[tokio::test]
async fn warmup_limit_at_exact_threshold_affects_only_siblings_even_with_credits() {
    let (_server, f, account, observation) =
        prepared(json!({"gemini-weekly":{"limitPercent":20}})).await;
    for model in ["fixture-model", "neon-low", "claude"] {
        let quota = f
            .quota
            .scheduling(std::slice::from_ref(&account), model, None)
            .await
            .unwrap();
        assert_eq!(quota[account.id()].exhausted, model != "claude");
    }
    let targets = f
        .quota
        .claim_warmups(
            &account,
            &observation,
            &["fixture-model".into(), "claude".into()],
            Utc::now(),
            false,
            &mut 1,
        )
        .await
        .unwrap();
    assert_eq!(targets, vec![("3p-5h".into(), vec!["claude".into()])]);
}

#[tokio::test]
async fn warmup_combines_cron_and_reset_and_fences_concurrent_workers() {
    let (_server, f, account, mut observation) = prepared(json!({
        "gemini-5h":{"warmup":{"model":"neon-low"}},
        "gemini-weekly":{"warmup":{"model":"fixture-model"}}
    }))
    .await;
    let now = Utc::now();
    let mut doc = observation.quota.expose_to_provider().clone();
    for bucket in doc["summary"]["groups"][0]["buckets"]
        .as_array_mut()
        .unwrap()
    {
        bucket["resetTime"] = json!(now + TimeDelta::minutes(1));
    }
    observation.quota = OpaqueProviderData::new(doc);
    assert!(
        f.quota
            .claim_warmups(&account, &observation, &[], now, false, &mut 1)
            .await
            .unwrap()
            .is_empty()
    );
    let models = ["fixture-model".into(), "neon-low".into(), "claude".into()];
    let due = now + TimeDelta::minutes(6);
    let (mut left, mut right) = (1, 1);
    let (a, b) = tokio::join!(
        f.quota
            .claim_warmups(&account, &observation, &models, due, false, &mut left),
        f.quota
            .claim_warmups(&account, &observation, &models, due, false, &mut right)
    );
    let mut targets = a.unwrap();
    targets.extend(b.unwrap());
    assert_eq!(
        targets,
        vec![
            (
                "gemini-5h".into(),
                vec!["neon-low".into(), "fixture-model".into()]
            ),
            ("3p-5h".into(), vec!["claude".into()])
        ]
    );
    assert!(
        f.quota
            .claim_warmups(
                &account,
                &observation,
                &models,
                due + TimeDelta::minutes(1),
                false,
                &mut 1
            )
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn warmup_skips_only_the_group_used_since_reset_and_preserves_the_next_window() {
    let (_server, f, account, mut observation) = prepared(json!({
        "gemini-5h":{"warmup":{"model":"neon-low"}},
        "3p-5h":{"warmup":{"model":"claude"}}
    }))
    .await;
    let now = Utc::now();
    let mut doc = observation.quota.expose_to_provider().clone();
    for group in doc["summary"]["groups"].as_array_mut().unwrap() {
        group["buckets"][0]["resetTime"] = json!(now + TimeDelta::minutes(1));
    }
    observation.quota = OpaqueProviderData::new(doc.clone());
    assert!(
        f.quota
            .claim_warmups(&account, &observation, &[], now, false, &mut 1)
            .await
            .unwrap()
            .is_empty()
    );
    *f.store.primary().model_generation.lock().unwrap() = Some((
        "fixture-model".into(),
        (now + TimeDelta::seconds(70)).into(),
    ));
    // 刷新已经返回下一轮的满额窗口，仍应检查前一轮登记的边界
    for group in doc["summary"]["groups"].as_array_mut().unwrap() {
        group["buckets"][0]["resetTime"] = json!(now + TimeDelta::hours(5));
        group["buckets"][0]["remainingFraction"] = json!(1.0);
    }
    observation.observed_at = (now + TimeDelta::minutes(2)).into();
    observation.quota = OpaqueProviderData::new(doc);
    let targets = f
        .quota
        .claim_warmups(
            &account,
            &observation,
            &[],
            now + TimeDelta::minutes(6),
            false,
            &mut 1,
        )
        .await
        .unwrap();
    assert_eq!(targets, vec![("3p-5h".into(), vec!["claude".into()])]);
    assert!(
        f.quota
            .claim_warmups(
                &account,
                &observation,
                &[],
                now + TimeDelta::minutes(7),
                false,
                &mut 1
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        f.quota
            .claim_warmups(
                &account,
                &observation,
                &[],
                now + TimeDelta::hours(6),
                false,
                &mut 1
            )
            .await
            .unwrap()
            .len(),
        2
    );
}

fn next_windows(gemini_remaining: f64) -> ResponseTemplate {
    let mut value = two_group_quota();
    for (index, group) in value["quotaSummary"]["groups"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        for bucket in group["buckets"].as_array_mut().unwrap() {
            let hours = if bucket["refreshWindowLabel"] == "5h" {
                5
            } else {
                168
            };
            bucket["resetTime"] = json!(Utc::now() + TimeDelta::hours(hours));
            bucket["remainingFraction"] = json!(if index == 0 { gemini_remaining } else { 1.0 });
        }
    }
    ResponseTemplate::new(200).set_body_json(value)
}

fn set_boundaries(observation: &mut QuotaObservation, reset: chrono::DateTime<Utc>) {
    let mut data = observation.quota.expose_to_provider().clone();
    for group in data["summary"]["groups"].as_array_mut().unwrap() {
        for bucket in group["buckets"].as_array_mut().unwrap() {
            bucket["resetTime"] = json!(reset);
        }
    }
    observation.quota = OpaqueProviderData::new(data);
}

async fn queries(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/v1alpha:fetchQuotaStatus")
        .count()
}

#[tokio::test]
async fn warmup_refreshes_once_for_due_groups_and_rechecks_use_before_dispatch() {
    let (server, f, account, mut observation) = prepared(json!({
        "gemini-5h":{"warmup":{"model":"neon-low"}},
        "3p-5h":{"warmup":{"model":"claude"}}
    }))
    .await;
    let now = Utc::now();
    set_boundaries(&mut observation, now - TimeDelta::minutes(5));
    let mut budget = 1;
    assert!(
        f.quota
            .claim_warmups(
                &account,
                &observation,
                &[],
                now - TimeDelta::seconds(1),
                true,
                &mut budget
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(queries(&server).await, 1);
    Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(next_windows(0.9))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    let targets = f
        .quota
        .claim_warmups(&account, &observation, &[], now, true, &mut budget)
        .await
        .unwrap();
    assert_eq!(targets, vec![("3p-5h".into(), vec!["claude".into()])]);
    assert_eq!(budget, 1);
    let fresh = f.store.primary().quota.lock().unwrap().clone().unwrap();
    assert!(
        f.quota
            .claim_warmups(
                &account,
                &fresh,
                &[],
                now + TimeDelta::minutes(5),
                true,
                &mut budget
            )
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn warmup_hourly_probe_coalesces_groups_and_detects_early_reset() {
    let (server, f, account, mut observation) = prepared(json!({
        "gemini-weekly":{"warmup":{"model":"fixture-model"}},
        "3p-weekly":{"warmup":{"model":"claude"}}
    }))
    .await;
    let now = Utc::now();
    set_boundaries(&mut observation, now + TimeDelta::days(3));
    observation.observed_at = (now - TimeDelta::hours(1)).into();
    let mut budget = 1;
    for (at, enabled) in [(now - TimeDelta::seconds(1), true), (now, false)] {
        assert!(
            f.quota
                .claim_warmups(&account, &observation, &[], at, enabled, &mut budget)
                .await
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(queries(&server).await, 1);
    Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(next_windows(1.0))
        .with_priority(1)
        .expect(2)
        .mount(&server)
        .await;
    assert!(
        f.quota
            .claim_warmups(&account, &observation, &[], now, true, &mut budget)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(budget, 0);
    assert_eq!(queries(&server).await, 2);
    let fresh = f.store.primary().quota.lock().unwrap().clone().unwrap();
    let boundary = chrono::DateTime::from(fresh.observed_at);
    assert!(
        f.quota
            .claim_warmups(
                &account,
                &fresh,
                &[],
                boundary + TimeDelta::seconds(299),
                true,
                &mut budget
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(queries(&server).await, 2);
    let targets = f
        .quota
        .claim_warmups(
            &account,
            &fresh,
            &[],
            boundary + TimeDelta::minutes(5),
            true,
            &mut budget,
        )
        .await
        .unwrap();
    assert_eq!(
        targets,
        vec![
            ("gemini-5h".into(), vec!["fixture-model".into()]),
            ("3p-5h".into(), vec!["claude".into()])
        ]
    );
}

#[tokio::test]
async fn warmup_failed_queries_reserve_separate_probe_and_reset_retry_intervals() {
    for (window, seconds) in [("weekly", 3600), ("5h", 300)] {
        let (server, f, account, mut observation) = prepared(json!({
            (format!("gemini-{window}")):{"warmup":{"model":"fixture-model"}}
        }))
        .await;
        let now = Utc::now();
        observation.observed_at = (now - TimeDelta::hours(2)).into();
        let end = if window == "weekly" {
            now + TimeDelta::days(1)
        } else {
            now - TimeDelta::minutes(5)
        };
        set_boundaries(&mut observation, end);
        Mock::given(path("/v1alpha:fetchQuotaStatus"))
            .respond_with(ResponseTemplate::new(503))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        let mut budget = 1;
        assert!(
            f.quota
                .claim_warmups(&account, &observation, &[], now, true, &mut budget)
                .await
                .is_err()
        );
        let next = now + TimeDelta::seconds(seconds);
        let mut budget = 1;
        assert!(
            f.quota
                .claim_warmups(
                    &account,
                    &observation,
                    &[],
                    next - TimeDelta::seconds(1),
                    true,
                    &mut budget
                )
                .await
                .unwrap()
                .is_empty()
        );
        // 到期再次进入额度服务，仍遵守上游错误触发的账号退避
        assert!(
            f.quota
                .claim_warmups(&account, &observation, &[], next, true, &mut budget)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn warmup_probes_exclude_short_windows_and_unused_weekly_buckets() {
    let (server, f, account, mut observation) = prepared(json!({
        "gemini-5h":{"warmup":{"model":"neon-low"}},
        "3p-weekly":{"warmup":{"model":"claude"}}
    }))
    .await;
    let now = Utc::now();
    set_boundaries(&mut observation, now + TimeDelta::hours(3));
    observation.observed_at = (now - TimeDelta::hours(2)).into();
    let mut data = observation.quota.expose_to_provider().clone();
    data["summary"]["groups"][1]["buckets"][1]["remainingFraction"] = json!(1.0);
    observation.quota = OpaqueProviderData::new(data);
    let mut budget = 1;
    assert!(
        f.quota
            .claim_warmups(&account, &observation, &[], now, true, &mut budget)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(budget, 1);
    assert_eq!(queries(&server).await, 1);
}
