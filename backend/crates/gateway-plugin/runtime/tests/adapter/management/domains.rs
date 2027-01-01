//! 同一管理调用中的账号事实、公开设置与派生队列请求

use super::{Environment, PluginManagementService, install, registration, request};
use futures::future::BoxFuture;
use gateway_core::engine::middleware::{MiddlewareError, http};
use http_body_util::{BodyExt as _, Full};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct QueueDispatcher(Mutex<Vec<http::Context>>);

impl http::Dispatcher for QueueDispatcher {
    fn dispatch(
        &self,
        context: http::Context,
        request: http::Request,
    ) -> BoxFuture<'static, Result<http::Response, MiddlewareError>> {
        assert_eq!(request.method(), "POST");
        assert_eq!(request.uri(), "/api/admin/queues");
        assert_eq!(request.headers()["content-type"], "application/json");
        self.0.lock().unwrap().push(context);
        Box::pin(async move {
            let body = request.into_body().collect().await.unwrap().to_bytes();
            let query: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(query["accountIds"].as_array().unwrap().len(), 1);
            assert_eq!(query["clientKeyIds"], json!([]));
            let envelope = json!({"code":200,"message":"OK","data":{
                "accounts":[{
                    "accountId":query["accountIds"][0],
                    "ordinary":{"waiting":null,"inFlight":0},
                    "reserved":{"waiting":0,"inFlight":null}
                }],
                "clientKeys":[]
            }});
            Ok(http::Response::new(
                Full::new(bytes::Bytes::from(serde_json::to_vec(&envelope).unwrap()))
                    .map_err(|never| match never {})
                    .boxed_unsync(),
            ))
        })
    }
}

#[tokio::test]
async fn host_domains_share_management_identity_and_preserve_settings_conflict() {
    let Some(environment) = Environment::create().await else {
        eprintln!("SKIP: plugin integration environment absent");
        return;
    };
    let account = environment.account(None).await;
    let instance = install(
        &environment,
        json!({
            "sdk_session":true,
            "host_domains":true,
            "management_registration":registration()
        }),
    )
    .await;
    let (runtime, core) = environment.runtime().await;
    let admin = environment.bind_admin_accounts(&runtime, &core).await;
    runtime
        .bind_services(&admin.services().public_services())
        .unwrap();
    let dispatcher = Arc::new(QueueDispatcher::default());
    let port: Arc<dyn http::Dispatcher> = dispatcher.clone();
    runtime.bind_http(&port).unwrap();
    let service = PluginManagementService::new(
        runtime.clone(),
        environment.store.admin_ports().plugins(),
        core.snapshots(),
    );
    let settings = environment.store.admin_ports().settings();
    let original = settings
        .load_runtime_settings()
        .await
        .unwrap()
        .config_revision;
    let target = service.views().await.unwrap().remove(0).target;
    let response = service.handle(&target, request()).await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.body).unwrap(),
        json!({
            "revision":original.get(),
            "conflict":"conflict",
            "queues":{
                "accounts":[{
                    "accountId":account.as_str(),
                    "ordinary":{"waiting":null,"inFlight":0},
                    "reserved":{"waiting":0,"inFlight":null}
                }],
                "clientKeys":[]
            }
        })
    );
    assert_eq!(
        settings
            .load_runtime_settings()
            .await
            .unwrap()
            .config_revision,
        original
    );
    {
        let calls = dispatcher.0.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let child = &calls[0];
        assert_eq!(child.request_id, "management-test");
        assert_eq!(child.plugin_instance_id.as_ref(), Some(&instance.id));
        assert_ne!(child.parent_call_id.as_ref().unwrap(), &child.call_id);
        assert!(child.extensions.contains(&instance.id));
    }
    runtime.shutdown().await;
    drop(service);
    drop(admin);
    drop(core);
    drop(runtime);
    drop(settings);
    environment.close().await;
}
