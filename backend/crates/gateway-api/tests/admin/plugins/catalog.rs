//! 验证插件目录各读取入口的鉴权、查询范围与返回字段

#[tokio::test]
async fn catalog_separates_list_detail_history_and_runtime_projections() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use gateway_admin::ports::plugins::PluginStore as _;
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
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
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
    // 已停用的 Provider 仍要在列表、详情和运行诊断中保留同一份排空状态
    let mut instances = fixture
        .plugin_ports
        .load_instances()
        .await
        .unwrap()
        .instances;
    instances[0].artifact_sha256 = platform["artifacts"][0]["metadata"]["sha256"]
        .as_str()
        .unwrap()
        .into();
    instances[0].enabled = false;
    instances[0].configuration = serde_json::json!({"provider_id":"p-test","region":"lab"});
    *fixture.plugin_ports.instances.lock().unwrap() = Some(instances);
    let list = fetch("instances", StatusCode::OK).await;
    let provider = fetch("catalog/test.platform", StatusCode::OK).await;
    assert_eq!(list, provider["configurations"]);
    let instance = &list[0];
    // 平台能力不改变宿主配置项的字段范围
    assert!(
        instance
            .as_object()
            .unwrap()
            .keys()
            .eq(detail["configurations"][0].as_object().unwrap().keys())
    );
    assert_eq!(instance["enabled"], false);
    assert_eq!(instance["configuration"]["region"], "lab");
    let diagnostics = fetch("instances/runtime", StatusCode::OK).await;
    assert_eq!(
        instance["runtime"],
        diagnostics["instances"]["plugin-instance-diagnostic"]
    );
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/admin/plugins/instances/delete")
                .header("x-request-id", "req_plugin_drain")
                .header("cookie", "cpr_session=valid-session")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"id":instance["id"]}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        fetch("artifacts?pluginId=test.missing", StatusCode::OK).await,
        serde_json::json!([])
    );
    assert_eq!(
        fetch("artifacts?pluginId=test.icon", StatusCode::OK).await[0]["metadata"],
        fetch("artifacts", StatusCode::OK).await[0]["metadata"]
    );
    fetch("catalog?pageSize=0", StatusCode::UNPROCESSABLE_ENTITY).await;
    for query in [
        "catalog?page=0",
        "catalog?status=bogus",
        "artifacts?pluginId=",
    ] {
        fetch(query, StatusCode::BAD_REQUEST).await;
    }
}
