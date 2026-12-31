//! 验证插件目录各读取入口的鉴权、查询范围与返回字段

#[tokio::test]
async fn catalog_separates_list_detail_history_and_runtime_projections() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt as _;
    let fixture = super::super::AdminTestFixture::new().await;
    fixture.auth.insert_session("valid-session");
    let router =
        gateway_api::admin::router::<super::super::AdminTestState>().with_state(fixture.state());
    for path in ["catalog", "catalog/test.icon", "instances/runtime"] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/admin/plugins/{path}"))
                    .header("x-request-id", "req_plugin_catalog_unauthorized")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let fetch = |path: &'static str, expected| {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/admin/plugins/{path}"))
                        .header("x-request-id", "req_plugin_catalog")
                        .header("cookie", "cpr_session=valid-session")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            assert_eq!(
                status,
                expected,
                "{path}: {}",
                String::from_utf8_lossy(&bytes)
            );
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            body["data"].clone()
        }
    };
    let page = fetch("catalog?search=ICON&page=1&pageSize=10", StatusCode::OK).await;
    assert_eq!(page["page"]["total"], 1);
    assert_eq!(page["page"]["pageSize"], 10);
    let item = &page["items"][0];
    assert_eq!(item["pluginId"], "test.icon");
    assert_eq!(item["versionCount"], 1);
    assert_eq!(item["status"], "failed");
    assert!(item.get("configurationSchema").is_none());
    assert!(item["current"].get("configuration").is_none());
    let detail = fetch("catalog/test.icon", StatusCode::OK).await;
    assert_eq!(detail["versionCount"], 1);
    assert!(
        detail["artifacts"][0]
            .get("configurationDefaults")
            .is_none()
    );
    let platform = fetch("catalog/test.platform", StatusCode::OK).await;
    assert_eq!(
        platform["artifacts"][0]["configurationDefaults"],
        serde_json::json!({"region":"lab"})
    );
    assert!(detail["configurations"][0].get("configuration").is_some());
    assert!(
        fetch("catalog/test.missing", StatusCode::OK)
            .await
            .is_null()
    );
    let runtime = fetch("instances/runtime", StatusCode::OK).await;
    assert_eq!(runtime["configRevision"], 7);
    assert_eq!(runtime["pendingCount"], 0);
    assert_eq!(
        runtime["instances"]["plugin-instance-diagnostic"],
        item["current"]["runtime"]
    );
    assert_eq!(
        fetch("artifacts?pluginId=test.missing", StatusCode::OK).await,
        serde_json::json!([])
    );
    assert_eq!(
        fetch("artifacts?pluginId=test.icon", StatusCode::OK).await[0]["metadata"],
        fetch("artifacts", StatusCode::OK).await[0]["metadata"]
    );
    for query in [
        "catalog?page=0",
        "catalog?status=bogus",
        "catalog?pageSize=0",
        "artifacts?pluginId=",
    ] {
        fetch(query, StatusCode::BAD_REQUEST).await;
    }
}
