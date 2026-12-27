//! 真实插件通过宿主业务快照读取归档，验证跨调用隔离、取消与审计

use crate::support::environment::Environment;
use gateway_admin::{
    BackupExporter, model::plugins::management::PluginManagementRequest,
    ports::plugin_management::PluginManagement,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn backup_archive_follows_parent_and_releases_capacity() {
    let Some(environment) = Environment::create().await else {
        return;
    };
    environment.prepare_empty_analytics().await;
    let marker = environment.directory.path().join("open-archive");
    environment.install_plugin(json!({
        "sdk_session": true,
        "backup_marker": marker,
        "management_registration":{"routes":[{"method":"POST","path":"backup","request_content_types":[],"response_content_types":["application/json"]}]}
    })).await;
    let (runtime, core) = environment
        .runtime_with_limits(gateway_plugin_runtime::RpcLimits {
            maximum_buffered_body_bytes: 8192,
            ..Default::default()
        })
        .await;
    let ports = environment.store.admin_ports();
    let exporter = Arc::new(BackupExporter::new(ports.backup().dump(), ports.auth()));
    runtime.bind_backup(&exporter).unwrap();
    let generation = core
        .snapshots()
        .acquire()
        .unwrap()
        .extensions()
        .unwrap()
        .clone();
    let target = runtime.views(&generation).await.unwrap().remove(0).target;
    let invoke = |query: &str| {
        runtime.handle(
            &generation,
            &target,
            PluginManagementRequest {
                request_context: None,
                headers: vec![],
                method: "POST".into(),
                path: "backup".into(),
                query: query.into(),
                content_type: None,
                body: vec![],
                request_id: "plugin-backup".into(),
            },
        )
    };
    {
        let holding = invoke("hold");
        tokio::pin!(holding);
        tokio::select! {
            _ = &mut holding => panic!("读取应当仍在等待"),
            _ = tokio::time::sleep(Duration::from_secs(30)) => panic!("未能创建归档"),
            () = async {
                while !marker.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        let probe = invoke("probe").await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&probe.body).unwrap(),
            json!(["permission_denied", "capacity"])
        );
        // 丢弃父调用，插件端没有执行 close
    }
    let response = invoke("read").await.unwrap();
    let facts: Value = serde_json::from_slice(&response.body).unwrap();
    assert!(facts["chunks"].as_u64().unwrap() > 1);
    assert!(facts["file_name"].as_str().unwrap().ends_with(".sql.gz"));
    assert_ne!(
        facts["backup_id"],
        std::fs::read_to_string(&marker).unwrap()
    );
    let requests = environment.audit_requests("backup.archive_exported").await;
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|id| id.starts_with(&format!("plugin:{}:scope:", target.instance_id)))
    );
    assert!(
        environment
            .audit_requests("backup.created")
            .await
            .is_empty()
    );
    drop(generation);
    environment.release_plugin_accounts(&runtime);
    runtime.shutdown().await;
    drop(exporter);
    drop(ports);
    drop(core);
    drop(runtime);
    environment.close().await;
}
