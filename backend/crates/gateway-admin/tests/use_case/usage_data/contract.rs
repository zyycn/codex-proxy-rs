//! 跨模块行为合同测试

use super::*;

#[test]
fn instance_queries_use_the_callers_platform_only_for_its_own_records() {
    let actor = UsageActor::Plugin {
        publisher: "example".into(),
        name: "test".into(),
        instance_id: "own".into(),
        provider_id: Some("p-test".into()),
    };
    let own = ProviderScope::PluginInstance("own".into());
    for (scope, requested, expected) in [
        (None, None, Some("p-test")),
        (Some(own.clone()), None, Some("p-test")),
        (Some(own.clone()), Some("p-other"), Some("p-other")),
        (
            Some(ProviderScope::PluginInstance("past".into())),
            None,
            None,
        ),
        (Some(ProviderScope::All), None, None),
        (Some(ProviderScope::Builtin), None, None),
        (Some(ProviderScope::Provider("p-other".into())), None, None),
    ] {
        let mut filter: UsageRecordFilter = serde_json::from_value(json!({
            "start_ms": 0, "end_ms": 1, "scope": scope, "provider": requested
        }))
        .unwrap();
        actor.apply_read_scope(&mut filter);
        assert_eq!(filter.provider.as_deref(), expected);
        assert_eq!(filter.scope.as_ref(), Some(scope.as_ref().unwrap_or(&own)));
    }
}

#[test]
fn counters_preserve_integer_precision_and_reject_json_numbers() {
    assert_eq!(
        serde_json::from_value::<UsageCount>(json!(u64::MAX.to_string()))
            .unwrap()
            .get(),
        u64::MAX
    );
    assert_eq!(
        serde_json::from_value::<UsageDelta>(json!(i64::MIN.to_string()))
            .unwrap()
            .get(),
        i64::MIN
    );
    for value in [json!(1), json!("1.5"), json!("+1")] {
        assert!(serde_json::from_value::<UsageCount>(value.clone()).is_err());
        assert!(serde_json::from_value::<UsageDelta>(value).is_err());
    }
}

#[tokio::test]
async fn usage_mutations_require_a_trusted_actor() {
    let admin = super::super::AdminHarness::new().build().await;
    let registry = admin.public_services();
    let denied = registry
        .call("usage.records.write", json!({"changes":[]}))
        .await
        .unwrap_err();
    assert!(denied.message.contains("trusted caller"));
    assert!(
        registry
            .call(
                "usage.records.write",
                json!({"changes":[],"actor":{"kind":"system"}})
            )
            .await
            .is_err()
    );
}

#[test]
fn sdk_wire_types_match_host_contracts() {
    use quote::ToTokens as _;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let items = |path: std::path::PathBuf| {
        syn::parse_file(&std::fs::read_to_string(path).unwrap())
            .unwrap()
            .items
            .into_iter()
            .filter(|item| {
                matches!(
                    item,
                    syn::Item::Struct(_)
                        | syn::Item::Enum(_)
                        | syn::Item::Impl(_)
                        | syn::Item::Type(_)
                )
            })
            .map(|item| item.into_token_stream().to_string())
            .collect::<Vec<_>>()
    };
    for name in [
        "value.rs",
        "record.rs",
        "query.rs",
        "read.rs",
        "aggregate.rs",
        "pricing.rs",
        "error.rs",
    ] {
        assert_eq!(
            items(root.join("src/model/usage_data").join(name)),
            items(
                root.join("../gateway-plugin/sdk/src/call/services/usage")
                    .join(name)
            ),
            "{name}"
        );
    }
}

#[tokio::test]
async fn batch_and_wire_limits_fail_before_reaching_storage() {
    let admin = super::super::AdminHarness::new().build().await;
    let registry = admin.public_services();
    for (operation, input) in [
        (
            "usage.records.get",
            json!({"id":"req","scope":{"plugin_instance":"invalid"}}),
        ),
        (
            "usage.records.list",
            json!({"filter":{"start_ms":0,"end_ms":1,"provider_operation":"名".repeat(43)}}),
        ),
        (
            "usage.aggregates.list",
            json!({"filter":{"start_ms":0,"end_ms":1,"scope":{"provider":""}}}),
        ),
    ] {
        let error = registry.call(operation, input).await.unwrap_err();
        assert_eq!(error.kind, "invalid_input");
    }
    for name in ["usage.records.list", "usage.aggregates.list"] {
        for limit in [0, USAGE_DATA_MAX_PAGE_SIZE + 1] {
            let error = registry
                .call(
                    name,
                    json!({"filter":{"start_ms":0,"end_ms":1},"limit":limit}),
                )
                .await
                .unwrap_err();
            assert_eq!(error.kind, "invalid_input");
        }
    }
    let changes = (0..501)
        .map(|i| json!({"kind":"delete","id":format!("item_{i}")}))
        .collect::<Vec<_>>();
    let too_many = gateway_admin::public_service::scope_actor(
        UsageActor::System,
        registry.call("usage.records.write", json!({"changes":changes})),
    )
    .await
    .unwrap_err();
    assert_eq!(too_many.kind, "capacity_exceeded");
    let oversized = registry
        .call(
            "usage.records.get",
            json!({"id":"x".repeat(USAGE_DATA_MAX_REQUEST_BYTES)}),
        )
        .await
        .unwrap_err();
    assert_eq!(oversized.kind, "capacity_exceeded");
}
