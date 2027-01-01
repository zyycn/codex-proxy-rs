//! 实例和插件操作取自当次执行；历史明细和外部贡献不推断归属。

use super::*;
use crate::postgres::{
    execution::{accepted_request, endpoints::endpoint_attempt, successful_core_finalization},
    execution_store,
};
use gateway_core::{
    engine::{ExecutionStore, ProviderExecutionIdentity},
    lifecycle::CancellationToken,
    metering::ProviderReportedCost,
    operation::OperationKind,
    routing::ProviderOrigin,
};
use serde_json::json;
use uuid::Uuid;

const PROVIDER: &str = "p-video";
const EXTERNAL: &str = "legacy-import";
const CREATE: &str = "video.create";
const WATCH: &str = "video.watch";

async fn write_requests(db: &TestDatabase, store: &PgUsageDataStore) -> ProviderScope {
    let first = Uuid::new_v4().to_string();
    let other = Uuid::new_v4().to_string();
    let execution = execution_store(&db.pool);
    for (id, instance, operation, transport, status) in [
        ("req_a_other", &other, CREATE, "http_json", 202),
        ("req_b_first", &first, CREATE, "http_json", 202),
        ("req_c_first", &first, WATCH, "websocket", 101),
    ] {
        let mut request = accepted_request(id);
        request.started_at = (start() + TimeDelta::seconds(1)).into();
        request.deadline_at = (request.started_at + Duration::from_secs(30)).into();
        request.protocol = "provider-http".into();
        request.operation = OperationKind::ProviderHttp;
        request.endpoint = "/videos".into();
        request.client_transport = transport.into();
        request.requested_model = None;
        let mut attempt = endpoint_attempt(&request, PROVIDER);
        attempt.provider_origin = ProviderOrigin::Plugin {
            instance_id: instance.clone(),
            plugin_id: "video".into(),
        };
        attempt.provider_operation = Some(operation.into());
        let mut result = successful_core_finalization(id);
        result.provider = Some(ProviderExecutionIdentity {
            kind: attempt.provider_kind.clone(),
            origin: attempt.provider_origin.clone(),
            operation: attempt.provider_operation.clone(),
        });
        result.completed_at = request.started_at + Duration::from_secs(1);
        result.downstream_committed_at = Some(result.completed_at);
        result.client_status_code = Some(status);
        if operation == WATCH {
            result.usage.input_tokens = Some(7);
            result.usage.output_tokens = Some(2);
            result.usage.total_tokens = Some(9);
        }
        result.upstream_status_code = Some(201);
        result.upstream_transport = Some("http_json".into());
        result.provider_metadata_json = Some(json!({"task_id":id}).to_string());
        result.cost = ProviderReportedCost::from_usd_ticks(5_000_000_000)
            .unwrap()
            .into_estimate();
        execution
            .create_model_request_with_attempt(request, attempt)
            .await
            .unwrap();
        execution.finalize_model_request(result).await.unwrap();
    }

    // 外部导入的原生明细只有平台，既无注册表身份也没有插件业务操作。
    let mut history = data(7);
    history.provider = Some(PROVIDER.into());
    let mut external = data(11);
    external.provider = Some(EXTERNAL.into());
    let mut gateway = data(0);
    gateway.provider = None;
    gateway.account_ref = None;
    gateway.outcome = UsageOutcome::Failed;
    store
        .write_records(records(vec![
            UsageRecordChange::Put {
                id: "history".into(),
                data: Box::new(history),
            },
            UsageRecordChange::Put {
                id: "a_external".into(),
                data: Box::new(external),
            },
            UsageRecordChange::Put {
                id: "gateway".into(),
                data: Box::new(gateway),
            },
            put("builtin", 3),
        ]))
        .await
        .unwrap();
    ProviderScope::PluginInstance(first)
}

fn scoped(scope: ProviderScope) -> UsageRecordFilter {
    UsageRecordFilter {
        scope: Some(scope),
        ..filter()
    }
}

fn page(filter: UsageRecordFilter, limit: u16) -> UsagePageQuery {
    UsagePageQuery {
        filter,
        cursor: None,
        limit: gateway_admin::model::PageSize::new(limit).unwrap(),
    }
}

#[tokio::test]
async fn scope_precedes_pagination_and_matches_detail_and_scan() {
    let Some(db) = TestDatabase::create("usage_provider_scope").await else {
        return;
    };
    let store = PgUsageDataStore::new(db.pool.clone(), observability_query_budget());
    let scope = write_requests(&db, &store).await;
    let ProviderScope::PluginInstance(instance) = &scope else {
        unreachable!()
    };
    let first = store
        .list_records(page(scoped(scope.clone()), 1))
        .await
        .unwrap();
    assert_eq!(first.items.len(), 1);
    let row = &first.items[0];
    assert_eq!(row.id, "req_b_first");
    assert_eq!(row.provider_origin.as_deref(), Some("plugin"));
    assert_eq!(row.provider_instance_id.as_deref(), Some(instance.as_str()));
    assert_eq!(row.provider_operation.as_deref(), Some(CREATE));
    assert_eq!(row.client_status_code, Some(202));
    assert_eq!(row.upstream_status_code, Some(201));
    assert_eq!(
        row.provider_observation,
        Some(json!({"task_id":"req_b_first"}))
    );
    assert_eq!(row.data.operation, "provider_http");
    assert_eq!(
        row,
        &store
            .get_record(GetUsageRecord {
                id: row.id.clone(),
                scope: Some(scope.clone()),
            })
            .await
            .unwrap()
    );
    let mut query = page(scoped(scope.clone()), 1);
    query.cursor = Some(first.next_cursor.unwrap());
    let second = store.list_records(query).await.unwrap();
    assert_eq!(second.items[0].id, "req_c_first");
    assert_eq!(second.items[0].client_status_code, Some(101));
    assert!(second.next_cursor.is_none());
    for (id, scope) in [
        ("req_a_other", scope.clone()),
        ("history", scope.clone()),
        ("req_b_first", ProviderScope::Builtin),
        ("history", ProviderScope::Builtin),
        ("gateway", ProviderScope::Builtin),
        ("a_external", ProviderScope::Builtin),
        ("builtin", ProviderScope::Provider(PROVIDER.into())),
    ] {
        assert_eq!(
            store
                .get_record(GetUsageRecord {
                    id: id.into(),
                    scope: Some(scope)
                })
                .await
                .unwrap_err()
                .kind,
            UsageErrorKind::NotFound
        );
    }
    // 未知平台在排序中位于内置请求之前，不能占用页容量或制造下一页。
    let builtin = store
        .list_records(page(scoped(ProviderScope::Builtin), 1))
        .await
        .unwrap();
    assert_eq!(builtin.items[0].id, "builtin");
    assert!(builtin.next_cursor.is_none());
    let all = store
        .list_records(page(scoped(ProviderScope::All), 10))
        .await
        .unwrap();
    assert_eq!(all.items.len(), 7);
    assert!(all.items.iter().any(|row| row.id == "gateway"));
    let external = store
        .get_record(GetUsageRecord {
            id: "a_external".into(),
            scope: Some(ProviderScope::Provider(EXTERNAL.into())),
        })
        .await
        .unwrap();
    assert_eq!(external, all.items[0]);
    let mut selected = scoped(scope);
    selected.provider_operation = Some(WATCH.into());
    let items = store
        .list_records(page(selected.clone(), 10))
        .await
        .unwrap()
        .items;
    assert_eq!(items, second.items);
    for (records, list) in [
        (selected, items),
        (scoped(ProviderScope::Builtin), builtin.items),
        (scoped(ProviderScope::All), all.items),
    ] {
        let mut scan = store
            .open_read(
                UsageReadQuery::Records(ScanUsageRecords {
                    filter: UsageReadFilter {
                        records,
                        routing_group_ref: None,
                    },
                    batch_size: Some(8),
                }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let batch = scan.next_batch().await.unwrap();
        assert!(batch.complete);
        assert_eq!(batch.items.len(), list.len());
        for (item, row) in batch.items.iter().zip(list) {
            let UsageReadItem::Record(fact) = item else {
                panic!("scoped fact expected")
            };
            assert_eq!(fact.id, row.id);
            assert_eq!(fact.provider_origin, row.provider_origin);
            assert_eq!(fact.provider_instance_id, row.provider_instance_id);
            assert_eq!(fact.provider_operation, row.provider_operation);
            if fact.provider_operation.as_deref() == Some(WATCH) {
                assert!(fact.request_counted && fact.usage_counted);
            }
        }
        scan.close().await;
    }
    db.close().await;
}

async fn by_operation(
    store: &PgUsageDataStore,
    filter: UsageRecordFilter,
) -> Vec<UsageStatisticsRow> {
    read::statistics(
        store,
        UsageReadFilter {
            records: filter,
            routing_group_ref: None,
        },
        UsageGrouping::ProviderOperation,
    )
    .await
}

#[tokio::test]
async fn put_preserves_execution_identity_but_can_correct_imported_providers() {
    let Some(db) = TestDatabase::create("usage_provider_put").await else {
        return;
    };
    let store = PgUsageDataStore::new(db.pool.clone(), observability_query_budget());
    let scope = write_requests(&db, &store).await;
    let id = "req_b_first";
    let get = || GetUsageRecord {
        id: id.into(),
        scope: Some(scope.clone()),
    };
    let original = store.get_record(get()).await.unwrap();
    let error = store
        .write_records(records(vec![put("history", 9), put(id, 10)]))
        .await
        .unwrap_err();
    assert_eq!(error.kind, UsageErrorKind::InvalidInput);
    assert_eq!(store.get_record(get()).await.unwrap(), original);
    let history = || GetUsageRecord {
        id: "history".into(),
        scope: None,
    };
    assert_eq!(
        store
            .get_record(history())
            .await
            .unwrap()
            .data
            .provider
            .as_deref(),
        Some(PROVIDER)
    );

    store
        .write_records(records(vec![
            put("history", 9),
            UsageRecordChange::Put {
                id: id.into(),
                data: Box::new(original.data),
            },
        ]))
        .await
        .unwrap();
    let rewritten = store.get_record(get()).await.unwrap();
    assert_eq!(rewritten.provider_origin, original.provider_origin);
    assert_eq!(
        rewritten.provider_instance_id,
        original.provider_instance_id
    );
    assert_eq!(rewritten.provider_operation, original.provider_operation);
    assert_eq!(
        store
            .get_record(history())
            .await
            .unwrap()
            .data
            .provider
            .as_deref(),
        Some("openai")
    );
    db.close().await;
}

fn request_count(row: &UsageStatisticsRow) -> u64 {
    row.metrics.values[&UsageMetric::RequestCount].get()
}

#[tokio::test]
async fn full_buckets_and_facts_agree_on_scope_and_unassigned_contributions() {
    let Some(db) = TestDatabase::create("usage_provider_stats").await else {
        return;
    };
    let store = PgUsageDataStore::new(db.pool.clone(), observability_query_budget());
    let instance = write_requests(&db, &store).await;
    drain_analytics(&db.pool).await;
    let mut imported = contribution("plugin", 7, 14, "0");
    let UsageAggregateChange::Put { aggregate } = &mut imported else {
        unreachable!()
    };
    aggregate.identity.dimensions.provider = Some(PROVIDER.into());
    // 即使同名也不能将贡献的网关操作当成插件操作。
    aggregate.identity.dimensions.operation = Some(CREATE.into());
    let mut unassigned = contribution("unassigned", 2, 4, "2");
    let UsageAggregateChange::Put { aggregate } = &mut unassigned else {
        unreachable!()
    };
    aggregate.identity.dimensions.provider = None;
    let mut external = contribution("legacy", 5, 10, "5");
    let UsageAggregateChange::Put { aggregate } = &mut external else {
        unreachable!()
    };
    aggregate.identity.dimensions.provider = Some(EXTERNAL.into());
    store
        .write_aggregates(aggregates(vec![
            imported,
            unassigned,
            external,
            contribution("builtin", 3, 6, "0.25"),
        ]))
        .await
        .unwrap();

    let provider = ProviderScope::Provider(PROVIDER.into());
    for (scope, native, contributions, expected, cost) in [
        (ProviderScope::Builtin, 1, 1, 4, "0.25"),
        (ProviderScope::Provider("openai".into()), 1, 1, 4, "0.25"),
        (ProviderScope::Provider(EXTERNAL.into()), 1, 1, 6, "5"),
        (provider.clone(), 4, 1, 11, "1.5"),
        (instance.clone(), 2, 0, 2, "1"),
        (ProviderScope::All, 7, 4, 24, "8.75"),
    ] {
        let records = scoped(scope);
        let page = store
            .list_aggregates(page(records.clone(), 10))
            .await
            .unwrap();
        assert_eq!(page.items.len(), contributions);
        let rows = by_operation(&store, records.clone()).await;
        let key = read::statistics(
            &store,
            UsageReadFilter {
                records,
                routing_group_ref: None,
            },
            UsageGrouping::Key,
        )
        .await;
        assert_eq!(rows[0], key[0]);
        assert_eq!(rows[0].metrics.native_request_count.get(), native);
        assert_eq!(request_count(&rows[0]), expected);
        assert_eq!(rows[0].metrics.costs[0].amount, cost);
        assert_eq!(rows[1..].iter().map(request_count).sum::<u64>(), expected);
    }

    let groups = by_operation(&store, scoped(provider)).await;
    let grouped: BTreeMap<_, _> = groups[1..]
        .iter()
        .map(|row| {
            let group = row.group.as_ref().unwrap();
            (
                (
                    group.provider_operation.as_deref(),
                    group.unassigned_contribution,
                ),
                request_count(row),
            )
        })
        .collect();
    assert_eq!(
        grouped,
        BTreeMap::from([
            ((Some(CREATE), false), 2),
            ((Some(WATCH), false), 1),
            ((None, false), 1),
            ((None, true), 7),
        ])
    );
    let mut selected = scoped(instance);
    selected.provider_operation = Some(WATCH.into());
    let rows = by_operation(&store, selected.clone()).await;
    let metrics = &rows[0].metrics;
    assert_eq!(metrics.values[&UsageMetric::CompletedRequestCount].get(), 1);
    assert_eq!(metrics.values[&UsageMetric::TotalTokens].get(), 9);
    assert_eq!(metrics.costs[0].amount, "0.5");
    selected.provider_operation = Some(CREATE.into());
    let rows = by_operation(&store, selected.clone()).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(request_count(&rows[0]), 1);
    assert_eq!(rows[0].metrics.costs[0].amount, "0.5");
    selected.scope = Some(ProviderScope::All);
    assert!(
        store
            .list_aggregates(page(selected.clone(), 1))
            .await
            .unwrap()
            .items
            .is_empty()
    );
    let by_key = read::statistics(
        &store,
        UsageReadFilter {
            records: selected,
            routing_group_ref: None,
        },
        UsageGrouping::Key,
    )
    .await;
    assert_eq!(request_count(&by_key[0]), 2);
    assert_eq!(by_key[0].metrics.contribution_count.get(), 0);
    db.close().await;
}

#[tokio::test]
async fn every_builtin_registration_is_visible_in_records_contributions_and_rollups() {
    use gateway_admin::ports::provider::BuiltinProviders;

    let Some(db) = TestDatabase::create("usage_registered_builtins").await else {
        return;
    };
    let store = PgUsageDataStore::new(db.pool.clone(), observability_query_budget());
    let mut requests = Vec::new();
    let mut contributions = Vec::new();
    for &kind in BuiltinProviders::KINDS {
        let mut record = data(1);
        record.provider = Some(kind.to_owned());
        requests.push(UsageRecordChange::Put {
            id: format!("record_{kind}"),
            data: Box::new(record),
        });
        let mut change = contribution(kind, 2, 4, "0.25");
        let UsageAggregateChange::Put { aggregate } = &mut change else {
            unreachable!()
        };
        aggregate.identity.dimensions.provider = Some(kind.to_owned());
        contributions.push(change);
    }
    store.write_records(records(requests)).await.unwrap();
    store
        .write_aggregates(aggregates(contributions))
        .await
        .unwrap();
    drain_analytics(&db.pool).await;
    let records = scoped(ProviderScope::Builtin);
    let expected = BuiltinProviders::KINDS.len();
    let limit = u16::try_from(expected).unwrap();
    assert_eq!(
        store
            .list_records(page(records.clone(), limit))
            .await
            .unwrap()
            .items
            .len(),
        expected
    );
    assert_eq!(
        store
            .list_aggregates(page(records.clone(), limit))
            .await
            .unwrap()
            .items
            .len(),
        expected
    );
    let stats = read::statistics(
        &store,
        UsageReadFilter {
            records,
            routing_group_ref: None,
        },
        UsageGrouping::Key,
    )
    .await;
    assert_eq!(request_count(&stats[0]), 3 * u64::from(limit));
    db.close().await;
}
