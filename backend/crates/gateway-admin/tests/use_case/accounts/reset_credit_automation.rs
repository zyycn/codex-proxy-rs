//! 自动重置的持久幂等恢复、低频发现与账号独立错峰

use super::*;
use gateway_admin::{
    model::reset_credit_automation::*,
    ports::reset_credit_automation::ResetCreditAutomationStore as _,
};
use gateway_core::{
    engine::middleware::{self, FrozenMiddlewarePlan, MiddlewarePlan},
    routing::extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference},
};

#[derive(Debug)]
struct ServiceForwarder;

impl ExtensionSetLease for ServiceForwarder {
    fn is_ready(&self) -> bool {
        true
    }
}

impl MiddlewarePlan for ServiceForwarder {
    fn has_service(&self) -> bool {
        true
    }

    fn handle_service(
        &self,
        _: middleware::service::Context,
        input: middleware::service::Value,
        next: middleware::service::Next,
    ) -> BoxFuture<'static, Result<middleware::service::Value, middleware::service::Error>> {
        Box::pin(async move {
            // 模拟 RPC 回调跨任务执行 next，且该任务带有另一插件的身份
            tokio::spawn(gateway_admin::public_service::scope_actor(
                gateway_admin::model::usage_data::UsageActor::Plugin {
                    publisher: "test".into(),
                    name: "forwarder".into(),
                    instance_id: "forwarding-plugin".into(),
                    provider_id: None,
                },
                next.run(input),
            ))
            .await
            .unwrap()
        })
    }

    fn handle(
        &self,
        _: middleware::MiddlewareContext,
        request: middleware::MiddlewareRequest,
        next: middleware::MiddlewareNext,
    ) -> BoxFuture<'static, Result<middleware::MiddlewareResponse, middleware::MiddlewareError>>
    {
        next.run(request)
    }
}

#[tokio::test]
async fn public_service_reads_and_updates_reset_credit_automation_with_host_identity() {
    use gateway_admin::{
        model::usage_data::UsageActor,
        public_service::{Origin, Plan, scope, scope_actor},
    };

    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events.clone());
    let services = accounts_service(provider, store.clone()).await;
    let registry = services.public_services();
    let read = "accounts.reset_credit_automation_status";
    let write = "accounts.set_reset_credit_automation";
    let initial = registry.call(read, json!("acct_test")).await.unwrap();
    assert_eq!(initial["enabled"], false);
    assert_eq!(initial["lead_minutes"], 10);

    let actor = UsageActor::Plugin {
        publisher: "test".into(),
        name: "automation".into(),
        instance_id: "installed-plugin".into(),
        provider_id: None,
    };
    let middleware = Arc::new(ServiceForwarder);
    let plan = FrozenMiddlewarePlan::new(
        middleware.clone(),
        ExtensionSetReference::new(
            ExtensionSetId::new("service-forwarder".into()).unwrap(),
            middleware,
        ),
    );
    let origin = Origin {
        request_id: "plugin-request".into(),
        call_id: "plugin-parent".into(),
        cancellation: Default::default(),
        extensions: Default::default(),
        plan: Plan::Frozen(Some(plan)),
    };
    let error = scope(
        origin.clone(),
        registry.call(write, json!(["acct_test", true])),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind, "invalid");
    let enabled = scope_actor(
        actor.clone(),
        scope(
            origin.clone(),
            registry.call(write, json!(["acct_test", true])),
        ),
    )
    .await
    .unwrap();
    let status: ResetCreditAutomationStatus = serde_json::from_value(enabled.clone()).unwrap();
    assert!(status.enabled);
    assert!(status.next_discovery_at.is_some());
    assert_eq!(
        registry.call(read, json!("acct_test")).await.unwrap(),
        enabled
    );
    assert!(store.automations.lock().unwrap()["acct_test"].enabled);
    let audit = store.audit_requests();
    assert_eq!(audit.len(), 1);
    assert!(audit[0].starts_with("plugin:installed-plugin:request:plugin-request:call:"));

    let repeated = scope_actor(
        actor.clone(),
        scope(
            origin.clone(),
            registry.call(write, json!(["acct_test", true])),
        ),
    )
    .await
    .unwrap();
    assert_eq!(repeated, enabled);
    assert_eq!(store.audit_requests(), audit);

    let disabled = scope_actor(
        actor,
        scope(origin, registry.call(write, json!(["acct_test", false]))),
    )
    .await
    .unwrap();
    assert_eq!(disabled["enabled"], false);
    assert!(disabled["next_discovery_at"].is_null());
    assert!(disabled["next_consume_at"].is_null());
    assert!(!store.automations.lock().unwrap()["acct_test"].enabled);
    assert_eq!(store.audit_requests().len(), 2);
    assert!(!recorded(&events).contains(&"provider.reset_credits"));
}

#[tokio::test]
async fn public_service_automation_rejects_invalid_and_cancelled_writes_without_side_effects() {
    use gateway_admin::{
        model::usage_data::UsageActor,
        public_service::{Origin, Plan, scope, scope_actor},
    };

    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events);
    let services = accounts_service(provider.clone(), store.clone()).await;
    let registry = services.public_services();
    let write = "accounts.set_reset_credit_automation";
    // 直接服务调用也必须有可信主体，输入不能自报管理员身份
    let error = registry
        .call(write, json!(["acct_test", true]))
        .await
        .unwrap_err();
    assert_eq!(error.kind, "invalid");
    let error = scope_actor(
        UsageActor::System,
        registry.call(
            write,
            json!([{"actor": "admin_api_key"}, "acct_test", true]),
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind, "invalid");
    let error = scope_actor(
        UsageActor::System,
        registry.call(write, json!(["acct_test", true])),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind, "invalid");
    assert_eq!(
        error.message,
        gateway_admin::model::problem::AccountError::AutoResetUnsupported.to_string()
    );

    enable_capability(&provider);
    store.set_accounts(Vec::new());
    let error = scope_actor(
        UsageActor::System,
        registry.call(write, json!(["acct_test", true])),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind, "not_found");
    let cancellation = gateway_core::lifecycle::CancellationToken::new();
    cancellation.cancel();
    let error = scope_actor(
        UsageActor::System,
        scope(
            Origin {
                request_id: "cancelled".into(),
                call_id: "parent".into(),
                cancellation,
                extensions: Default::default(),
                plan: Plan::Frozen(None),
            },
            registry.call(write, json!(["acct_test", true])),
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind, "unavailable");
    assert!(store.automations.lock().unwrap().is_empty());
    assert!(store.audit_requests().is_empty());
}

fn enable_capability(provider: &FakeProviderAdmin) {
    let mut capabilities = provider.capabilities.lock().unwrap();
    capabilities.reset_credits = true;
    capabilities.consume_reset_credit = true;
}

fn plan(expires_at: chrono::DateTime<Utc>) -> ResetCreditAutomation {
    ResetCreditAutomation {
        account_id: "acct_test".into(),
        enabled: true,
        revision: 1,
        next_run_at: Utc::now(),
        state: ResetCreditAutomationState {
            next_weekly_check_at: None,
            awaiting_weekly_recovery_since: None,
            next_discovery_at: Utc::now() + TimeDelta::days(1),
            credits: vec![PlannedResetCredit {
                id: "card_1".into(),
                expires_at,
            }],
            pending: None,
            retry_at: None,
            failures: 0,
            last_result: None,
        },
    }
}

// 按实际错峰算法反推到期时间，让用例以临期触发时刻为基准
fn plan_due_at(due: chrono::DateTime<Utc>) -> ResetCreditAutomation {
    let mut record = plan(due);
    let credit = &mut record.state.credits[0];
    credit.expires_at += due - credit.consume_at(&record.account_id, 10);
    record
}

fn card(
    expires_at: chrono::DateTime<Utc>,
) -> gateway_admin::model::provider_credentials::ProviderResetCredit {
    gateway_admin::model::provider_credentials::ProviderResetCredit {
        id: "card_1".into(),
        status: Some("available".into()),
        expires_at: Some(expires_at),
        title: None,
        reset_type: None,
    }
}

#[tokio::test]
async fn automation_restores_pending_idempotency_after_service_restart() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events.clone());
    let expiry = Utc::now() + TimeDelta::minutes(5);
    provider.reset_credits.lock().unwrap().push(card(expiry));
    *provider.reset_credit_failure.lock().unwrap() = Some(ProviderAdminErrorKind::Ambiguous);
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), plan(expiry));
    let account_id = ProviderAccountId::new("acct_test").unwrap();
    let services = accounts_service(provider.clone(), store.clone()).await;
    services
        .accounts()
        .reconcile_reset_credit_automation(account_id.clone())
        .await
        .expect_err("unknown consume result");
    let persisted = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    let pending = persisted.state.pending.as_ref().unwrap();
    let command = provider.reset_credit_commands()[0].clone();
    assert_eq!(
        pending.redeem_request_id,
        command.redeem_request_id.to_string()
    );
    assert_eq!(command.redeem_request_id.get_version_num(), 4);
    assert_eq!(provider.quota_requests().len(), 0);
    services
        .accounts()
        .reconcile_reset_credit_automation(account_id.clone())
        .await
        .unwrap();
    assert_eq!(
        provider.reset_credit_commands().len(),
        1,
        "wait until persisted retry time"
    );
    store
        .automations
        .lock()
        .unwrap()
        .get_mut("acct_test")
        .unwrap()
        .state
        .retry_at = Some(Utc::now() - TimeDelta::seconds(1));
    drop(services);
    let restarted = threshold_services(provider.clone(), store.clone(), Some(0), true).await;
    restarted
        .accounts()
        .reconcile_reset_credit_automation(account_id)
        .await
        .unwrap();
    assert_eq!(provider.reset_credit_commands(), [command.clone(), command]);
    assert_eq!(
        recorded(&events)
            .iter()
            .filter(|e| **e == "provider.reset_credits")
            .count(),
        2
    );
    let record = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert!(record.state.pending.is_none());
    assert!(record.state.credits.is_empty());
    assert_eq!(record.state.last_result.as_deref(), Some("reset"));
    assert!(provider.quota_requests().iter().any(|q| q.refresh));
}

#[tokio::test]
async fn automation_only_queries_due_accounts_and_rechecks_credit_before_consume() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events.clone());
    let mut record = plan(Utc::now() + TimeDelta::hours(6));
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), record.clone());
    let services = accounts_service(provider.clone(), store.clone()).await;
    let account_id = ProviderAccountId::new("acct_test").unwrap();
    services
        .accounts()
        .reconcile_reset_credit_automation(account_id.clone())
        .await
        .unwrap();
    assert!(!recorded(&events).contains(&"provider.reset_credits"));
    record.state.credits[0].expires_at = Utc::now() + TimeDelta::minutes(5);
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), record);
    store.set_accounts(vec![paused_account("openai")]);
    services
        .accounts()
        .reconcile_reset_credit_automation(account_id.clone())
        .await
        .unwrap();
    assert!(!recorded(&events).contains(&"provider.reset_credits"));

    store.set_accounts(vec![account_record("openai")]);
    services
        .accounts()
        .reconcile_reset_credit_automation(account_id)
        .await
        .unwrap();
    assert!(recorded(&events).contains(&"provider.reset_credits"));
    assert!(
        provider.reset_credit_commands().is_empty(),
        "disappeared credit must never be consumed"
    );
}

#[tokio::test]
async fn automation_defaults_off_and_disabled_pending_survives_reenable() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events.clone());
    let services = accounts_service(provider.clone(), store.clone()).await;
    let account_id = ProviderAccountId::new("acct_test").unwrap();
    assert!(
        !services
            .accounts()
            .reset_credit_automation_status(account_id.clone())
            .await
            .unwrap()
            .enabled
    );
    services
        .accounts()
        .set_reset_credit_automation(&context("enable"), account_id.clone(), true)
        .await
        .unwrap();
    let first = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert!(first.state.next_discovery_at >= Utc::now() - TimeDelta::seconds(1));
    let pending = PendingResetCredit {
        credit: PlannedResetCredit {
            id: "pending".into(),
            expires_at: Utc::now() + TimeDelta::hours(1),
        },
        redeem_request_id: uuid::Uuid::new_v4().to_string(),
    };
    store
        .automations
        .lock()
        .unwrap()
        .get_mut("acct_test")
        .unwrap()
        .state
        .pending = Some(pending.clone());
    services
        .accounts()
        .set_reset_credit_automation(&context("disable"), account_id.clone(), false)
        .await
        .unwrap();
    services
        .accounts()
        .reconcile_reset_credit_automation(account_id.clone())
        .await
        .unwrap();
    assert!(provider.reset_credit_commands().is_empty());
    services
        .accounts()
        .set_reset_credit_automation(&context("reenable"), account_id, true)
        .await
        .unwrap();
    let next = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.state.pending, Some(pending));
    assert_eq!(next.state.next_discovery_at, first.state.next_discovery_at);
}

#[tokio::test]
async fn automation_schedules_each_account_inside_the_lead_window_and_next_local_day() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events);
    let now = Utc::now();
    let expiry = now + TimeDelta::days(2);
    provider.reset_credits.lock().unwrap().push(card(expiry));
    let accounts = (0..100)
        .map(|n| {
            let mut account = account_record("openai");
            account.id = format!("acct_{n}");
            let mut record = plan(expiry);
            record.account_id = account.id.clone();
            record.state.next_discovery_at = now - TimeDelta::seconds(1);
            store
                .automations
                .lock()
                .unwrap()
                .insert(account.id.clone(), record);
            account
        })
        .collect::<Vec<_>>();
    store.set_accounts(accounts.clone());
    let services = accounts_service(provider, store.clone()).await;
    let timezone = gateway_core::time::DeploymentTimeZone::default();
    let start = timezone.days_after(now, 1).unwrap();
    let end = timezone.days_after(now, 2).unwrap();
    let mut times = std::collections::BTreeSet::new();
    for account in accounts {
        let id = ProviderAccountId::new(account.id.clone()).unwrap();
        services
            .accounts()
            .reconcile_reset_credit_automation(id.clone())
            .await
            .unwrap();
        let status = services
            .accounts()
            .reset_credit_automation_status(id)
            .await
            .unwrap();
        let discovery = status.next_discovery_at.unwrap();
        assert!(discovery >= start && discovery < end);
        times.insert(status.next_consume_at.unwrap());
    }
    assert!(
        times.len() > 30,
        "accounts must not all fire at the same instant"
    );
    assert!(times.iter().all(
        |due| *due >= expiry - TimeDelta::minutes(10) && *due < expiry - TimeDelta::minutes(9)
    ));
}

#[tokio::test]
async fn automation_discards_externally_used_credit_and_stops_on_already_redeemed() {
    for already_redeemed_after_query in [false, true] {
        let events = events();
        let provider = FakeProviderAdmin::new("openai", events.clone());
        enable_capability(&provider);
        let store = FakeAccountStore::new("openai", events.clone());
        let expiry = Utc::now() + TimeDelta::minutes(5);
        let mut remote_credit = card(expiry);
        if !already_redeemed_after_query {
            remote_credit.status = Some("redeemed".into());
        }
        provider.reset_credits.lock().unwrap().push(remote_credit);
        *provider.reset_credit_result.lock().unwrap() = "already_redeemed".into();
        store
            .automations
            .lock()
            .unwrap()
            .insert("acct_test".into(), plan(expiry));
        let services = accounts_service(provider.clone(), store.clone()).await;
        let account_id = ProviderAccountId::new("acct_test").unwrap();
        services
            .accounts()
            .reconcile_reset_credit_automation(account_id.clone())
            .await
            .unwrap();
        if already_redeemed_after_query {
            let stored = store
                .reset_credit_automation("acct_test")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                stored.next_run_at,
                stored.state.awaiting_weekly_recovery_since.unwrap() + TimeDelta::seconds(10)
            );
            advance_recovery(&store, 10);
            provider.set_quota(ProviderQuota {
                observed_at: Some(Utc::now()),
                ..weekly_quota(99.0)
            });
        }
        services
            .accounts()
            .reconcile_reset_credit_automation(account_id)
            .await
            .unwrap();
        assert_eq!(
            provider.reset_credit_commands().len(),
            usize::from(already_redeemed_after_query)
        );
        let stored = store
            .reset_credit_automation("acct_test")
            .await
            .unwrap()
            .unwrap();
        assert!(stored.state.credits.is_empty());
        assert!(stored.state.pending.is_none());
        assert!(stored.state.awaiting_weekly_recovery_since.is_none());
        assert_eq!(stored.next_run_at, stored.state.next_discovery_at);
        assert_eq!(
            provider
                .quota_requests()
                .iter()
                .filter(|q| q.refresh)
                .count(),
            if already_redeemed_after_query { 2 } else { 0 }
        );
        if already_redeemed_after_query {
            assert_eq!(
                stored.state.last_result.as_deref(),
                Some("already_redeemed")
            );
        }
    }
}

#[tokio::test]
async fn automation_daily_discovery_is_not_polled_again_after_success_or_failure() {
    for failed in [false, true] {
        let events = events();
        let provider = FakeProviderAdmin::new("openai", events.clone());
        enable_capability(&provider);
        if failed {
            provider.fail_next(ProviderAdminErrorKind::Unavailable);
        }
        let store = FakeAccountStore::new("openai", events.clone());
        let mut record = plan(Utc::now() + TimeDelta::days(3));
        record.state.credits.clear();
        record.state.next_discovery_at = Utc::now() - TimeDelta::seconds(1);
        store
            .automations
            .lock()
            .unwrap()
            .insert("acct_test".into(), record);
        let services = accounts_service(provider.clone(), store.clone()).await;
        let id = ProviderAccountId::new("acct_test").unwrap();
        let first = services
            .accounts()
            .reconcile_reset_credit_automation(id.clone())
            .await;
        assert_eq!(first.is_err(), failed);
        let scheduled = store
            .reset_credit_automation("acct_test")
            .await
            .unwrap()
            .unwrap()
            .state
            .next_discovery_at;
        services
            .accounts()
            .reconcile_reset_credit_automation(id)
            .await
            .unwrap();
        assert_eq!(
            recorded(&events)
                .iter()
                .filter(|e| **e == "provider.reset_credits")
                .count(),
            1
        );
        assert_eq!(
            store
                .reset_credit_automation("acct_test")
                .await
                .unwrap()
                .unwrap()
                .state
                .next_discovery_at,
            scheduled
        );
        assert!(scheduled > Utc::now());
    }
}

#[tokio::test]
async fn automation_cancelled_discovery_preserves_next_random_time_across_restart() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events.clone());
    let mut record = plan(Utc::now() + TimeDelta::days(3));
    record.state.credits.clear();
    record.state.next_discovery_at = Utc::now() - TimeDelta::seconds(1);
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), record);
    let (release, gate) = tokio::sync::oneshot::channel();
    *provider.reset_credit_query_gate.lock().unwrap() = Some(gate);
    let services = accounts_service(provider.clone(), store.clone()).await;
    let task = tokio::spawn(async move {
        services
            .accounts()
            .reconcile_reset_credit_automation(ProviderAccountId::new("acct_test").unwrap())
            .await
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        provider.reset_credit_query_started.notified(),
    )
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    drop(release);
    let before = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert!(before.state.next_discovery_at > Utc::now());
    let restarted = accounts_service(provider.clone(), store.clone()).await;
    restarted
        .accounts()
        .reconcile_reset_credit_automation(ProviderAccountId::new("acct_test").unwrap())
        .await
        .unwrap();
    let after = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        before.state.next_discovery_at,
        after.state.next_discovery_at
    );
    assert_eq!(
        recorded(&events)
            .iter()
            .filter(|e| **e == "provider.reset_credits")
            .count(),
        1
    );
}

#[tokio::test]
async fn manual_redemption_while_disabled_does_not_restore_the_used_plan_on_reenable() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events);
    let mut record = plan(Utc::now() + TimeDelta::days(1));
    record.state.credits.push(PlannedResetCredit {
        id: "card_2".into(),
        expires_at: Utc::now() + TimeDelta::days(2),
    });
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), record);
    let services = accounts_service(provider, store.clone()).await;
    let account_id = ProviderAccountId::new("acct_test").unwrap();
    services
        .accounts()
        .set_reset_credit_automation(&context("disable-plan"), account_id.clone(), false)
        .await
        .unwrap();
    services
        .accounts()
        .consume_reset_credit(
            &context("manual-plan"),
            ConsumeProviderResetCredit {
                account_id: account_id.clone(),
                credit_id: Some("card_1".into()),
                redeem_request_id: uuid::Uuid::new_v4(),
            },
        )
        .await
        .unwrap();
    let status = services
        .accounts()
        .set_reset_credit_automation(&context("reenable-plan"), account_id, true)
        .await
        .unwrap();
    assert!(status.enabled);
    let records = store.automations.lock().unwrap();
    let ids = records["acct_test"]
        .state
        .credits
        .iter()
        .map(|credit| credit.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["card_2"]);
}

#[tokio::test]
async fn manual_redemption_removes_only_the_used_card_after_a_plan_conflict() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events);
    let mut record = plan(Utc::now() + TimeDelta::days(1));
    store
        .automations
        .lock()
        .unwrap()
        .insert(record.account_id.clone(), record.clone());
    record.revision += 1;
    record.state.credits.push(PlannedResetCredit {
        id: "card_2".into(),
        expires_at: Utc::now() + TimeDelta::days(2),
    });
    *store.automation_before_save.lock().unwrap() = Some(record);
    let services = accounts_service(provider.clone(), store.clone()).await;
    let result = services
        .accounts()
        .consume_reset_credit(
            &context("manual-plan-conflict"),
            ConsumeProviderResetCredit {
                account_id: ProviderAccountId::new("acct_test").unwrap(),
                credit_id: Some("card_1".into()),
                redeem_request_id: uuid::Uuid::new_v4(),
            },
        )
        .await
        .unwrap();
    assert_eq!(result.code, "reset");
    assert_eq!(provider.reset_credit_commands.lock().unwrap().len(), 1);
    let records = store.automations.lock().unwrap();
    let credits = &records["acct_test"].state.credits;
    assert_eq!(credits.len(), 1);
    assert_eq!(credits[0].id, "card_2");
}

#[tokio::test]
async fn disabled_automation_only_blocks_manual_consume_until_pending_credit_expires() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events);
    let mut record = plan(Utc::now() + TimeDelta::minutes(5));
    record.enabled = false;
    record.state.pending = Some(PendingResetCredit {
        credit: record.state.credits[0].clone(),
        redeem_request_id: uuid::Uuid::new_v4().to_string(),
    });
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), record.clone());
    let services = accounts_service(provider.clone(), store.clone()).await;
    let command = ConsumeProviderResetCredit {
        account_id: ProviderAccountId::new("acct_test").unwrap(),
        credit_id: Some("another_card".into()),
        redeem_request_id: uuid::Uuid::new_v4(),
    };
    services
        .accounts()
        .consume_reset_credit(&context("manual-with-pending"), command.clone())
        .await
        .expect_err("unresolved automation is still active");
    assert!(provider.reset_credit_commands().is_empty());
    record.state.pending.as_mut().unwrap().credit.expires_at = Utc::now() - TimeDelta::seconds(1);
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), record);
    services
        .accounts()
        .consume_reset_credit(&context("manual-with-pending"), command)
        .await
        .unwrap();
    assert_eq!(provider.reset_credit_commands().len(), 1);
}

async fn threshold_services(
    provider: Arc<FakeProviderAdmin>,
    store: Arc<FakeAccountStore>,
    max_remaining: Option<u32>,
    early: bool,
) -> AdminServices {
    automation_services(
        provider,
        store,
        StaticSettingsStore {
            reset_credit_on_low_weekly_quota: early,
            reset_credit_max_weekly_remaining_percent: max_remaining,
            ..Default::default()
        },
    )
    .await
}

async fn automation_services(
    provider: Arc<FakeProviderAdmin>,
    store: Arc<FakeAccountStore>,
    settings: StaticSettingsStore,
) -> AdminServices {
    super::super::AdminHarness::new()
        .accounts(store)
        .settings(Arc::new(settings))
        .provider(provider)
        .probe(Arc::new(SuccessfulAccountProbe))
        .build()
        .await
}

fn weekly_quota(used_percent: f64) -> ProviderQuota {
    ProviderQuota {
        upstream: None,
        windows: vec![ProviderQuotaWindow {
            upstream: None,
            key: "week".into(),
            group: "shortTerm".into(),
            label: "周额度".into(),
            limit_id: None,
            limit_name: None,
            role: None,
            local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
            window_seconds: Some(7 * 86_400),
            used_percent: Some(used_percent),
            reset_at: Some(Utc::now() + TimeDelta::days(1)),
            limit_reached: false,
            local_usage: None,
            provider_data: None,
        }],
        ..empty_quota()
    }
}

fn schedule_due_credit(provider: &FakeProviderAdmin, store: &FakeAccountStore) {
    enable_capability(provider);
    let expiry = Utc::now() + TimeDelta::minutes(5);
    provider.reset_credits.lock().unwrap().push(card(expiry));
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), plan(expiry));
}

fn manual_command() -> ConsumeProviderResetCredit {
    ConsumeProviderResetCredit {
        account_id: ProviderAccountId::new("acct_test").unwrap(),
        credit_id: Some("card_1".into()),
        redeem_request_id: uuid::Uuid::new_v4(),
    }
}

async fn current_automation(store: &FakeAccountStore) -> ResetCreditAutomation {
    store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap()
}

async fn wait_for_reset_credit_call(started: &tokio::sync::Notify) {
    tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
        .await
        .expect("重置卡上游请求未开始");
}

#[tokio::test]
async fn worker_excludes_manual_reset_before_pending_is_saved_but_allows_reading_cards() {
    let store = FakeAccountStore::new("openai", events());
    let provider = FakeProviderAdmin::new("openai", events());
    schedule_due_credit(&provider, &store);
    let worker = accounts_service(provider.clone(), store.clone()).await;
    let gateway = accounts_service(provider.clone(), store.clone()).await;
    let (release, gate) = tokio::sync::oneshot::channel();
    *provider.reset_credit_query_gate.lock().unwrap() = Some(gate);
    let id = ProviderAccountId::new("acct_test").unwrap();
    let (result, ()) = tokio::join!(
        worker
            .accounts()
            .reconcile_reset_credit_automation(id.clone()),
        async {
            wait_for_reset_credit_call(&provider.reset_credit_query_started).await;
            let before = current_automation(&store).await;
            assert!(before.state.pending.is_none());
            let error = gateway
                .accounts()
                .consume_reset_credit(&context("busy"), manual_command())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Conflict);
            assert_eq!(
                error.problem().type_uri,
                "/problems/account/reset-credit-busy"
            );
            assert_eq!(error.problem().status, 409);
            let error = gateway
                .accounts()
                .set_reset_credit_automation(&context("disable"), id.clone(), false)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Conflict);
            let cards = gateway
                .accounts()
                .reset_credits(&context("read"), id)
                .await
                .unwrap();
            assert_eq!(cards.available_count, 1);
            assert_eq!(current_automation(&store).await, before);
            assert!(provider.reset_credit_commands().is_empty());
            release.send(()).unwrap();
        }
    );
    result.unwrap();
    assert_eq!(provider.reset_credit_commands().len(), 1);
    assert!(
        store
            .try_lock_reset_credit("acct_test")
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn manual_reset_excludes_another_gateway_and_defers_the_worker_until_completion() {
    let store = FakeAccountStore::new("openai", events());
    let provider = FakeProviderAdmin::new("openai", events());
    schedule_due_credit(&provider, &store);
    let gateway = accounts_service(provider.clone(), store.clone()).await;
    let other = accounts_service(provider.clone(), store.clone()).await;
    let (release, gate) = tokio::sync::oneshot::channel();
    *provider.reset_credit_consume_gate.lock().unwrap() = Some(gate);
    let original = manual_command();
    let context = context("manual");
    let (result, ()) = tokio::join!(
        gateway
            .accounts()
            .consume_reset_credit(&context, original.clone()),
        async {
            wait_for_reset_credit_call(&provider.reset_credit_consume_started).await;
            let error = other
                .accounts()
                .consume_reset_credit(&context, manual_command())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Conflict);
            other
                .accounts()
                .reconcile_reset_credit_automation(original.account_id.clone())
                .await
                .unwrap();
            let record = current_automation(&store).await;
            assert_eq!(record.revision, 1);
            assert!(record.state.pending.is_none());
            release.send(()).unwrap();
        }
    );
    assert_eq!(result.unwrap().code, "reset");
    assert_eq!(provider.reset_credit_commands(), [original]);
    assert!(current_automation(&store).await.state.credits.is_empty());
}

#[tokio::test]
async fn lost_reset_credit_lock_prevents_initial_send_and_retry_after_refresh() {
    for lost_on in [1, 2] {
        let store = FakeAccountStore::new("openai", events());
        *store.lose_reset_credit_lock_on_check.lock().unwrap() = Some(lost_on);
        let provider = FakeProviderAdmin::new("openai", events());
        provider.fail_next(ProviderAdminErrorKind::CredentialRefreshRequired);
        let gateway = accounts_service(provider.clone(), store).await;
        let error = gateway
            .accounts()
            .consume_reset_credit(&context("lost"), manual_command())
            .await
            .unwrap_err();
        assert_eq!(
            error.kind(),
            gateway_admin::model::AdminErrorKind::Unavailable
        );
        assert_eq!(provider.reset_credit_commands().len(), lost_on - 1);
    }
}

// 将已确认用卡和下次检查一起前移，保留真实消费流程写入的其余状态
fn advance_recovery(store: &FakeAccountStore, elapsed: i64) -> chrono::DateTime<Utc> {
    let now = Utc::now();
    let since = now - TimeDelta::seconds(elapsed);
    let mut records = store.automations.lock().unwrap();
    let record = records.get_mut("acct_test").unwrap();
    record.state.awaiting_weekly_recovery_since = Some(since);
    record.state.next_weekly_check_at = Some(now);
    record.next_run_at = now;
    since
}

fn advance_retry(store: &FakeAccountStore) {
    store
        .automations
        .lock()
        .unwrap()
        .get_mut("acct_test")
        .unwrap()
        .state
        .retry_at = Some(Utc::now() - TimeDelta::seconds(1));
}

#[tokio::test]
async fn automation_weekly_threshold_is_optional_inclusive_and_uses_remaining_quota() {
    for (threshold, used, consume) in [
        (None, 0.0, true),
        (Some(70), 29.9, false),
        (Some(70), 30.0, true),
        (Some(0), 99.9, false),
        (Some(0), 100.0, true),
        (Some(100), 0.0, true),
    ] {
        let provider = FakeProviderAdmin::new("openai", events());
        let store = FakeAccountStore::new("openai", events());
        schedule_due_credit(&provider, &store);
        provider.set_quota(weekly_quota(used));
        let services = threshold_services(provider.clone(), store.clone(), threshold, false).await;
        services
            .accounts()
            .reconcile_reset_credit_automation(ProviderAccountId::new("acct_test").unwrap())
            .await
            .unwrap();
        assert_eq!(
            !provider.reset_credit_commands().is_empty(),
            consume,
            "threshold={threshold:?}, used={used}"
        );
        let quota_requests = provider.quota_requests();
        // 消费成功已有一次回读；未设置上限时不增加消费前查询
        assert_eq!(
            quota_requests.len(),
            usize::from(threshold.is_some()) + usize::from(consume)
        );
        assert!(quota_requests.iter().all(|request| request.refresh));
        let record = store
            .reset_credit_automation("acct_test")
            .await
            .unwrap()
            .unwrap();
        assert!(record.state.pending.is_none());
        assert_eq!(record.state.credits.is_empty(), consume);
        if !consume {
            assert_eq!(
                record.state.last_result.as_deref(),
                Some("weekly_quota_above_threshold")
            );
            assert!(record.state.retry_at.unwrap() > Utc::now());
            assert!(record.state.retry_at.unwrap() <= record.state.credits[0].expires_at);
        }
    }
}

#[tokio::test]
async fn automation_retains_skipped_credit_and_refreshes_quota_on_next_attempt() {
    let provider = FakeProviderAdmin::new("openai", events());
    let store = FakeAccountStore::new("openai", events());
    schedule_due_credit(&provider, &store);
    provider.set_quota(weekly_quota(10.0));
    let services = threshold_services(provider.clone(), store.clone(), Some(70), false).await;
    let id = ProviderAccountId::new("acct_test").unwrap();
    services
        .accounts()
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    services
        .accounts()
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    assert!(provider.reset_credit_commands().is_empty());
    assert_eq!(provider.quota_requests().len(), 1);
    provider.set_quota(weekly_quota(40.0));
    advance_retry(&store);
    services
        .accounts()
        .reconcile_reset_credit_automation(id)
        .await
        .unwrap();
    assert_eq!(provider.reset_credit_commands().len(), 1);
    let record = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert!(record.state.credits.is_empty());
    assert!(record.state.retry_at.is_none());
}

#[tokio::test]
async fn automation_defers_missing_invalid_or_failed_weekly_quota() {
    let weekly = weekly_quota(90.0).windows.remove(0);
    let mut short = weekly.clone();
    short.window_seconds = Some(18_000);
    let mut model = weekly.clone();
    model.local_usage_attribution = QuotaLocalUsageAttribution::Unavailable;
    let mut month = weekly.clone();
    month.group = "monthly".into();
    month.window_seconds = Some(30 * 86_400);
    let mut missing_percent = weekly.clone();
    missing_percent.used_percent = None;
    for (quota, failure) in [
        (empty_quota(), None),
        (
            ProviderQuota {
                upstream: None,
                windows: vec![short, model, month],
                ..empty_quota()
            },
            None,
        ),
        (
            ProviderQuota {
                upstream: None,
                windows: vec![missing_percent],
                ..empty_quota()
            },
            None,
        ),
        (weekly_quota(f64::NAN), None),
        (
            weekly_quota(90.0),
            Some(ProviderAdminErrorKind::Unavailable),
        ),
    ] {
        let provider = FakeProviderAdmin::new("openai", events());
        let store = FakeAccountStore::new("openai", events());
        schedule_due_credit(&provider, &store);
        provider.set_quota(quota);
        *provider.quota_failure.lock().unwrap() = failure;
        let services = threshold_services(provider.clone(), store.clone(), Some(70), false).await;
        let result = services
            .accounts()
            .reconcile_reset_credit_automation(ProviderAccountId::new("acct_test").unwrap())
            .await;
        assert_eq!(result.is_err(), failure.is_some());
        assert!(provider.reset_credit_commands().is_empty());
        let record = store
            .reset_credit_automation("acct_test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            record.state.last_result.as_deref(),
            Some("weekly_quota_unavailable")
        );
        assert!(record.state.pending.is_none());
        assert_eq!(record.state.credits.len(), 1);
        assert!(record.state.retry_at.is_some());
    }
}

#[tokio::test]
async fn automation_nothing_to_reset_retains_credit_and_retries_with_a_new_key() {
    let provider = FakeProviderAdmin::new("openai", events());
    let store = FakeAccountStore::new("openai", events());
    schedule_due_credit(&provider, &store);
    *provider.reset_credit_result.lock().unwrap() = "nothing_to_reset".into();
    let services = accounts_service(provider.clone(), store.clone()).await;
    let id = ProviderAccountId::new("acct_test").unwrap();
    services
        .accounts()
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    let record = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record.state.last_result.as_deref(),
        Some("nothing_to_reset")
    );
    assert!(record.state.pending.is_none());
    assert_eq!(record.state.credits.len(), 1);
    services
        .accounts()
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    assert_eq!(provider.reset_credit_commands().len(), 1);
    advance_retry(&store);
    *provider.reset_credit_result.lock().unwrap() = "reset".into();
    services
        .accounts()
        .reconcile_reset_credit_automation(id)
        .await
        .unwrap();
    let commands = provider.reset_credit_commands();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].credit_id, commands[1].credit_id);
    assert_ne!(commands[0].redeem_request_id, commands[1].redeem_request_id);
    assert!(
        store
            .reset_credit_automation("acct_test")
            .await
            .unwrap()
            .unwrap()
            .state
            .credits
            .is_empty()
    );
}

#[tokio::test]
async fn early_use_checks_only_known_cards_and_confirms_low_quota_before_spending() {
    for (enabled, threshold, used, expiring, expected) in [
        (false, Some(10), 100.0, false, false),
        (true, None, 99.9, true, false),
        (true, None, 100.0, false, true),
        (true, Some(10), 90.0, false, true),
        (true, Some(100), 0.0, false, false),
    ] {
        let provider = FakeProviderAdmin::new("openai", events());
        let store = FakeAccountStore::new("openai", events());
        enable_capability(&provider);
        let expiry = Utc::now()
            + if expiring {
                TimeDelta::minutes(5)
            } else {
                TimeDelta::days(3)
            };
        provider.reset_credits.lock().unwrap().push(card(expiry));
        let mut record = plan(expiry);
        let credits = std::mem::take(&mut record.state.credits);
        store
            .automations
            .lock()
            .unwrap()
            .insert("acct_test".into(), record);
        let services =
            threshold_services(provider.clone(), store.clone(), threshold, enabled).await;
        let id = ProviderAccountId::new("acct_test").unwrap();
        provider.set_quota(weekly_quota(used));
        services
            .accounts()
            .reconcile_reset_credit_automation(id.clone())
            .await
            .unwrap();
        assert!(provider.quota_requests().is_empty());
        let no_card = store
            .reset_credit_automation("acct_test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(no_card.next_run_at, no_card.state.next_discovery_at);
        store
            .automations
            .lock()
            .unwrap()
            .get_mut("acct_test")
            .unwrap()
            .state
            .credits = credits;
        services
            .accounts()
            .reconcile_reset_credit_automation(id)
            .await
            .unwrap();
        assert_eq!(
            provider.reset_credit_commands().len(),
            usize::from(expected)
        );
        let status = services
            .accounts()
            .reset_credit_automation_status(ProviderAccountId::new("acct_test").unwrap())
            .await
            .unwrap();
        assert_eq!(
            status.weekly_trigger_remaining_percent,
            enabled.then_some(threshold.unwrap_or(0))
        );
        if enabled {
            assert!(status.next_consume_at.is_none());
        }
        let requests = provider.quota_requests();
        assert_eq!(
            requests.iter().filter(|r| !r.refresh).count(),
            usize::from(enabled)
        );
        assert_eq!(requests.iter().any(|r| r.refresh), expected);
        if enabled && !expected {
            assert!(
                store
                    .reset_credit_automation("acct_test")
                    .await
                    .unwrap()
                    .unwrap()
                    .next_run_at
                    <= Utc::now() + TimeDelta::seconds(90)
            );
        }
    }
}

#[tokio::test]
async fn combined_use_checks_either_condition_once_and_rechecks_the_actual_card() {
    for (threshold, used, planned_due, still_due, recovering, consume) in [
        (None, 99.9, false, false, false, false),
        (None, 100.0, false, false, false, true),
        (Some(10), 90.0, false, false, false, true),
        (Some(10), 90.0, false, false, true, false),
        (Some(10), 20.0, true, true, true, true),
        (Some(10), 95.0, true, true, false, true),
        (Some(10), 20.0, true, false, false, false),
    ] {
        let provider = FakeProviderAdmin::new("openai", events());
        let store = FakeAccountStore::new("openai", events());
        enable_capability(&provider);
        let now = Utc::now();
        let due = now + TimeDelta::minutes(5);
        let later = now + TimeDelta::days(2);
        let mut record = plan(if planned_due { due } else { later });
        record.state.awaiting_weekly_recovery_since = recovering.then_some(now);
        store
            .automations
            .lock()
            .unwrap()
            .insert("acct_test".into(), record);
        let mut replacement = card(later + TimeDelta::hours(1));
        replacement.id = "card_2".into();
        provider.reset_credits.lock().unwrap().push(replacement);
        if still_due || !planned_due {
            provider
                .reset_credits
                .lock()
                .unwrap()
                .push(card(if still_due { due } else { later }));
        }
        provider.set_quota(weekly_quota(used));
        let services = automation_services(
            provider.clone(),
            store.clone(),
            StaticSettingsStore {
                reset_credit_on_low_weekly_quota: true,
                reset_credit_also_on_expiry: true,
                reset_credit_max_weekly_remaining_percent: threshold,
            },
        )
        .await;
        let id = ProviderAccountId::new("acct_test").unwrap();
        let status = services
            .accounts()
            .reset_credit_automation_status(id.clone())
            .await
            .unwrap();
        assert!(status.also_on_expiry);
        assert_eq!(
            status.weekly_trigger_remaining_percent,
            Some(threshold.unwrap_or(0))
        );
        assert!(status.next_consume_at.is_some());
        services
            .accounts()
            .reconcile_reset_credit_automation(id)
            .await
            .unwrap();
        let commands = provider.reset_credit_commands();
        assert_eq!(
            commands.len(),
            usize::from(consume),
            "used={used}, planned_due={planned_due}, still_due={still_due}"
        );
        if consume {
            assert_eq!(commands[0].credit_id.as_deref(), Some("card_1"));
        }
        // 周额度触发前复核一次，确认用卡后再回读一次
        assert_eq!(
            provider
                .quota_requests()
                .iter()
                .filter(|request| request.refresh)
                .count(),
            usize::from(consume) + usize::from(consume && !still_due)
        );
        let saved = store
            .reset_credit_automation("acct_test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Some(saved.next_run_at), saved.state.next_weekly_check_at);
    }
}

#[tokio::test]
async fn combined_use_wakes_at_expiry_before_weekly_poll_or_retry() {
    let provider = FakeProviderAdmin::new("openai", events());
    let store = FakeAccountStore::new("openai", events());
    enable_capability(&provider);
    let services = automation_services(
        provider.clone(),
        store.clone(),
        StaticSettingsStore {
            reset_credit_on_low_weekly_quota: true,
            reset_credit_also_on_expiry: true,
            ..Default::default()
        },
    )
    .await;
    let id = ProviderAccountId::new("acct_test").unwrap();
    let due = Utc::now() + TimeDelta::seconds(15);
    let record = plan_due_at(due);
    provider
        .reset_credits
        .lock()
        .unwrap()
        .push(card(record.state.credits[0].expires_at));
    for retry in [false, true] {
        provider.set_quota(weekly_quota(if retry { 100.0 } else { 10.0 }));
        if retry {
            *provider.reset_credit_result.lock().unwrap() = "nothing_to_reset".into();
        }
        store
            .automations
            .lock()
            .unwrap()
            .insert("acct_test".into(), record.clone());
        services
            .accounts()
            .reconcile_reset_credit_automation(id.clone())
            .await
            .unwrap();
        let saved = store
            .reset_credit_automation("acct_test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.next_run_at, due);
        assert_eq!(saved.state.retry_at, retry.then_some(due));
    }
}

#[tokio::test]
async fn enabling_expiry_during_weekly_backoff_rechecks_the_credit_before_it_expires() {
    let provider = FakeProviderAdmin::new("openai", events());
    let store = FakeAccountStore::new("openai", events());
    enable_capability(&provider);
    let id = ProviderAccountId::new("acct_test").unwrap();
    let expiry = Utc::now() + TimeDelta::seconds(25);
    provider.reset_credits.lock().unwrap().push(card(expiry));
    let weekly = threshold_services(provider.clone(), store.clone(), Some(10), true).await;
    let combined = automation_services(
        provider.clone(),
        store.clone(),
        StaticSettingsStore {
            reset_credit_on_low_weekly_quota: true,
            reset_credit_also_on_expiry: true,
            reset_credit_max_weekly_remaining_percent: Some(10),
        },
    )
    .await;

    // 切换模式时 Store 会立即唤醒账号，但保留上一次检查的重试状态
    for (reason, should_consume) in [
        ("discovery_failed", false),
        ("nothing_to_reset", false),
        ("weekly_quota_above_threshold", true),
        ("weekly_quota_unavailable", true),
    ] {
        let mut record = plan(expiry);
        record.state.retry_at = Some(expiry);
        record.state.last_result = Some(reason.into());
        store
            .automations
            .lock()
            .unwrap()
            .insert("acct_test".into(), record);
        let before = provider.reset_credit_commands().len();
        weekly
            .accounts()
            .reconcile_reset_credit_automation(id.clone())
            .await
            .unwrap();
        assert_eq!(provider.reset_credit_commands().len(), before);
        let status = combined
            .accounts()
            .reset_credit_automation_status(id.clone())
            .await
            .unwrap();
        assert_eq!(
            status.next_consume_at.unwrap() < expiry,
            should_consume,
            "{reason}"
        );
        combined
            .accounts()
            .reconcile_reset_credit_automation(id.clone())
            .await
            .unwrap();
        assert_eq!(
            provider.reset_credit_commands().len(),
            before + usize::from(should_consume),
            "{reason}"
        );
    }
}

#[tokio::test]
async fn combined_use_rechecks_expiry_when_weekly_refresh_finishes() {
    for refresh_fails in [false, true] {
        let provider = FakeProviderAdmin::new("openai", events());
        let store = FakeAccountStore::new("openai", events());
        enable_capability(&provider);
        let services = automation_services(
            provider.clone(),
            store.clone(),
            StaticSettingsStore {
                reset_credit_on_low_weekly_quota: true,
                reset_credit_also_on_expiry: true,
                ..Default::default()
            },
        )
        .await;
        let id = ProviderAccountId::new("acct_test").unwrap();
        store
            .automations
            .lock()
            .unwrap()
            .insert("acct_test".into(), plan(Utc::now() + TimeDelta::days(1)));
        provider.set_quota(weekly_quota(100.0));
        let (release, gate) = tokio::sync::oneshot::channel();
        *provider.reset_credit_query_gate.lock().unwrap() = Some(gate);
        let (result, ()) = tokio::join!(
            services
                .accounts()
                .reconcile_reset_credit_automation(id.clone()),
            async {
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    provider.reset_credit_query_started.notified(),
                )
                .await
                .unwrap();
                let refresh = provider.pause_next_quota();
                let due = Utc::now() + TimeDelta::milliseconds(500);
                let record = plan_due_at(due);
                provider
                    .reset_credits
                    .lock()
                    .unwrap()
                    .push(card(record.state.credits[0].expires_at));
                release.send(()).unwrap();
                provider.wait_for_quota_requests(2).await;
                assert!(provider.quota_requests()[1].refresh);
                if refresh_fails {
                    provider.fail_next_quota(ProviderAdminErrorKind::Unavailable);
                } else {
                    provider.set_quota(weekly_quota(10.0));
                }
                // 让临期计划在上游复查仍未完成时到达
                while let Ok(remaining) = (due - Utc::now()).to_std() {
                    tokio::time::sleep(remaining).await;
                }
                refresh.send(()).unwrap();
            }
        );
        result.unwrap();
        let commands = provider.reset_credit_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].credit_id.as_deref(), Some("card_1"));
        let saved = store
            .reset_credit_automation("acct_test")
            .await
            .unwrap()
            .unwrap();
        assert!(saved.state.retry_at.is_none());
        assert!(saved.state.pending.is_none());
    }
}

#[tokio::test]
async fn early_use_rechecks_live_quota_and_waits_for_a_new_recovery_after_restart() {
    let provider = FakeProviderAdmin::new("openai", events());
    let store = FakeAccountStore::new("openai", events());
    enable_capability(&provider);
    let expiry = Utc::now() + TimeDelta::days(3);
    let mut later = card(expiry + TimeDelta::days(1));
    later.id = "later".into();
    *provider.reset_credits.lock().unwrap() = vec![later, card(expiry)];
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), plan(expiry));
    let id = ProviderAccountId::new("acct_test").unwrap();
    let services = threshold_services(provider.clone(), store.clone(), Some(10), true).await;
    let high = ProviderQuota {
        observed_at: Some(Utc::now()),
        ..weekly_quota(15.0)
    };
    provider.set_quota(weekly_quota(90.0));
    let (release, gate) = tokio::sync::oneshot::channel();
    *provider.reset_credit_query_gate.lock().unwrap() = Some(gate);
    let (result, ()) = tokio::join!(
        services
            .accounts()
            .reconcile_reset_credit_automation(id.clone()),
        async {
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                provider.reset_credit_query_started.notified(),
            )
            .await
            .unwrap();
            provider.set_quota(high.clone());
            release.send(()).unwrap();
        }
    );
    result.unwrap();
    assert!(provider.reset_credit_commands().is_empty());

    advance_retry(&store);
    provider.set_quota(weekly_quota(95.0));
    services
        .accounts()
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    let commands = provider.reset_credit_commands();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].credit_id.as_deref(), Some("card_1"));
    provider
        .reset_credits
        .lock()
        .unwrap()
        .retain(|credit| credit.id != "card_1");

    let services = threshold_services(provider.clone(), store.clone(), Some(10), true).await;
    for quota in [weekly_quota(95.0), high, weekly_quota(95.0)] {
        provider.set_quota(quota);
        services
            .accounts()
            .reconcile_reset_credit_automation(id.clone())
            .await
            .unwrap();
    }
    assert_eq!(provider.reset_credit_commands().len(), 1);
    provider.set_quota(ProviderQuota {
        observed_at: Some(Utc::now()),
        ..weekly_quota(20.0)
    });
    services
        .accounts()
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    provider.set_quota(weekly_quota(100.0));
    services
        .accounts()
        .reconcile_reset_credit_automation(id)
        .await
        .unwrap();
    let commands = provider.reset_credit_commands();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[1].credit_id.as_deref(), Some("later"));
}

#[tokio::test]
async fn weekly_recovery_is_observed_without_cards_after_a_failed_quota_readback() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events.clone());
    let expiry = Utc::now() + TimeDelta::days(3);
    provider.reset_credits.lock().unwrap().push(card(expiry));
    let mut record = plan(expiry);
    record.state.pending = Some(PendingResetCredit {
        credit: record.state.credits[0].clone(),
        redeem_request_id: uuid::Uuid::new_v4().to_string(),
    });
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), record);
    let id = ProviderAccountId::new("acct_test").unwrap();
    let services = threshold_services(provider.clone(), store.clone(), Some(10), true).await;
    let accounts = services.accounts();
    *provider.quota_failure.lock().unwrap() = Some(ProviderAdminErrorKind::Unavailable);
    accounts
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    let waiting = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert!(waiting.state.credits.is_empty());
    assert_eq!(waiting.state.last_result.as_deref(), Some("reset"));
    assert_eq!(
        waiting.next_run_at,
        waiting.state.awaiting_weekly_recovery_since.unwrap() + TimeDelta::seconds(10)
    );

    assert_eq!(
        recorded(&events)
            .iter()
            .filter(|event| **event == "provider.reset_credits")
            .count(),
        1
    );
    events.lock().unwrap().clear();
    provider.reset_credits.lock().unwrap().clear();
    provider.set_quota(ProviderQuota {
        observed_at: Some(Utc::now()),
        ..weekly_quota(20.0)
    });
    accounts
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    let recovered = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.next_run_at, recovered.state.next_discovery_at);
    assert!(!recorded(&events).contains(&"provider.reset_credits"));
    assert_eq!(
        provider
            .quota_requests()
            .iter()
            .map(|r| r.refresh)
            .collect::<Vec<_>>(),
        [true, false]
    );

    provider.set_quota(weekly_quota(95.0));
    let mut new_card = card(expiry);
    new_card.id = "next".into();
    provider.reset_credits.lock().unwrap().push(new_card);
    accounts
        .reset_credits(&context("new-card"), id.clone())
        .await
        .unwrap();
    accounts
        .reconcile_reset_credit_automation(id)
        .await
        .unwrap();
    let commands = provider.reset_credit_commands();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[1].credit_id.as_deref(), Some("next"));
}

#[tokio::test]
async fn immediate_readback_and_cached_weekly_recovery_wait_for_provider_confirmation() {
    let provider = FakeProviderAdmin::new("openai", events());
    let store = FakeAccountStore::new("openai", events());
    schedule_due_credit(&provider, &store);
    let services = accounts_service(provider.clone(), store.clone()).await;
    let accounts = services.accounts();
    let id = ProviderAccountId::new("acct_test").unwrap();
    let release = provider.pause_next_quota();
    let (result, ()) = tokio::join!(
        accounts.reconcile_reset_credit_automation(id.clone()),
        async {
            provider.wait_for_quota_requests(1).await;
            provider.set_quota(ProviderQuota {
                observed_at: Some(Utc::now()),
                weekly_recovery_pending: true,
                limit_reached: true,
                ..weekly_quota(0.0)
            });
            release.send(()).unwrap();
        }
    );
    result.unwrap();
    accounts
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    let waiting = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        waiting.next_run_at,
        waiting.state.awaiting_weekly_recovery_since.unwrap() + TimeDelta::seconds(10)
    );

    // 周窗口已确认恢复，即使短窗口仍耗尽也应停止复查
    advance_recovery(&store, 10);
    provider.set_quota(ProviderQuota {
        observed_at: Some(Utc::now()),
        limit_reached: true,
        ..weekly_quota(0.0)
    });
    accounts
        .reconcile_reset_credit_automation(id)
        .await
        .unwrap();
    let recovered = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert!(recovered.state.awaiting_weekly_recovery_since.is_none());
    assert_eq!(recovered.next_run_at, recovered.state.next_discovery_at);
    assert_eq!(provider.reset_credit_commands().len(), 1);
    assert_eq!(
        provider
            .quota_requests()
            .iter()
            .map(|r| r.refresh)
            .collect::<Vec<_>>(),
        [true, false, true]
    );
}

#[tokio::test]
async fn confirmed_reset_rechecks_stale_weekly_quota_until_recovered_without_redeeming_again() {
    let provider = FakeProviderAdmin::new("openai", events());
    let store = FakeAccountStore::new("openai", events());
    enable_capability(&provider);
    let expiry = Utc::now() + TimeDelta::days(2);
    provider.reset_credits.lock().unwrap().push(card(expiry));
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), plan(expiry));
    let id = ProviderAccountId::new("acct_test").unwrap();
    let settings = || StaticSettingsStore {
        reset_credit_on_low_weekly_quota: true,
        reset_credit_also_on_expiry: true,
        reset_credit_max_weekly_remaining_percent: Some(0),
    };
    provider.set_quota(weekly_quota(100.0));
    let services = automation_services(provider.clone(), store.clone(), settings()).await;
    services
        .accounts()
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    let saved = || store.automations.lock().unwrap()["acct_test"].clone();
    let waiting = saved();
    assert!(waiting.state.credits.is_empty());
    assert_eq!(
        waiting.next_run_at,
        waiting.state.awaiting_weekly_recovery_since.unwrap() + TimeDelta::seconds(10)
    );

    // 重启后提前唤醒只读缓存，不能推迟已落库的首次复查
    let restarted = automation_services(provider.clone(), store.clone(), settings()).await;
    let accounts = restarted.accounts();
    let refreshes = || {
        provider
            .quota_requests()
            .iter()
            .filter(|r| r.refresh)
            .count()
    };
    let initial = refreshes();
    accounts
        .reconcile_reset_credit_automation(id.clone())
        .await
        .unwrap();
    assert_eq!(refreshes(), initial);
    assert_eq!(saved().next_run_at, waiting.next_run_at);

    // 查询失败、旧快照和仍需 Provider 确认的周额度回升都不能结束复查
    for (elapsed, next) in [
        (11, Some(30)),
        (31, Some(60)),
        (61, Some(120)),
        (121, Some(421)),
        (422, Some(722)),
        (723, None),
    ] {
        let since = advance_recovery(&store, elapsed);
        if elapsed == 31 {
            *provider.quota_failure.lock().unwrap() = Some(ProviderAdminErrorKind::Unavailable);
        }
        let stale = elapsed == 61;
        let confirming = elapsed == 422;
        let used = if stale || confirming || next.is_none() {
            18.0
        } else {
            100.0
        };
        provider.set_quota(ProviderQuota {
            observed_at: Some(if stale { since } else { Utc::now() }),
            weekly_recovery_pending: confirming,
            limit_reached: confirming,
            ..weekly_quota(used)
        });
        let before = refreshes();
        accounts
            .reconcile_reset_credit_automation(id.clone())
            .await
            .unwrap();
        let record = saved();
        assert_eq!(refreshes(), before + 1);
        assert_eq!(provider.reset_credit_commands().len(), 1);
        assert!(record.state.pending.is_none());
        assert_eq!(record.state.last_result.as_deref(), Some("reset"));
        if let Some(next) = next {
            assert_eq!(record.state.awaiting_weekly_recovery_since, Some(since));
            assert_eq!(
                record.next_run_at,
                record.state.next_weekly_check_at.unwrap()
            );
            let target = since + TimeDelta::seconds(next);
            if elapsed < 120 {
                assert_eq!(record.next_run_at, target);
            } else {
                assert!(record.next_run_at >= target);
                assert!(record.next_run_at <= Utc::now() + TimeDelta::minutes(5));
            }
        } else {
            assert!(record.state.awaiting_weekly_recovery_since.is_none());
            assert_eq!(record.next_run_at, record.state.next_discovery_at);
        }
    }
}

#[tokio::test]
async fn reset_credit_automation_reconciles_an_unknown_result_before_retrying() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    enable_capability(&provider);
    let store = FakeAccountStore::new("openai", events.clone());
    let expiry = Utc::now() + TimeDelta::minutes(5);
    let mut record = plan(expiry);
    let pending = PendingResetCredit {
        credit: record.state.credits[0].clone(),
        redeem_request_id: uuid::Uuid::new_v4().to_string(),
    };
    record.state.pending = Some(pending.clone());
    store
        .automations
        .lock()
        .unwrap()
        .insert("acct_test".into(), record);
    let services = accounts_service(provider.clone(), store.clone()).await;
    services
        .accounts()
        .reconcile_reset_credit_automation(ProviderAccountId::new("acct_test").unwrap())
        .await
        .unwrap();
    let saved = store
        .reset_credit_automation("acct_test")
        .await
        .unwrap()
        .unwrap();
    assert!(provider.reset_credit_commands().is_empty());
    assert_eq!(saved.state.pending, Some(pending));
    assert!(saved.state.retry_at.unwrap() > Utc::now());
}
