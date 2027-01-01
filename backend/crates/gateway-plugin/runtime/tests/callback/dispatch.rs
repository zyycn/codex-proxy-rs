//! 通过真实插件进程验证精确分派、父调用的授权及取消后的流回收

use std::{sync::Arc, time::Duration};

use gateway_admin::{
    model::plugins::management::PluginManagementRequest,
    ports::{plugin_management::PluginManagement, plugins::PluginPreparation},
    public_service::Registry,
};
use gateway_core::routing::extensions::ExtensionSetReference;
use gateway_plugin_runtime::PluginRuntime;
use gateway_plugin_sdk::{
    Capability, Contributions, Stage,
    call::{host, middleware, provider, services, upstream_adapter},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, TcpStream},
};

async fn setup(queries: Value) -> (tempfile::TempDir, PluginRuntime, ExtensionSetReference) {
    let (cache, store, runtime) =
        crate::generation::setup_with_contributions(Contributions::from([
            crate::support::contribution(
                Capability::Management,
                vec![Stage::Management],
                vec![],
                vec![],
            ),
        ]))
        .await;
    let mut snapshot = store.snapshot.lock().unwrap().clone();
    snapshot.instances[0].configuration = json!({
        "management_registration":{"routes":[{
            "method":"GET","path":"dispatch","request_content_types":[],
            "response_content_types":["application/json"]
        }]},
        "data_queries":queries
    });
    let generation = PluginPreparation::prepare(&runtime, snapshot)
        .await
        .unwrap();
    (cache, runtime, generation)
}

pub(super) fn request() -> PluginManagementRequest {
    PluginManagementRequest {
        request_context: None,
        headers: Vec::new(),
        method: "GET".into(),
        path: "dispatch".into(),
        query: String::new(),
        content_type: None,
        body: Vec::new(),
        request_id: "callback-dispatch".into(),
    }
}

#[tokio::test]
async fn unknown_callback_methods_are_unsupported_without_affecting_known_methods() {
    let (_cache, runtime, generation) = setup(json!([
        {"method":"host.unknown","query":{}},
        {"method":"host.middleware.unknown","query":{}},
        {"method":"host.upstream.unknown","query":{}},
        {"method":"host.http.unknown","query":{}},
        {"method":host::HTTP_DO,"params":{}},
        {"method":middleware::NEXT_METHOD,"params":{}},
        {"method":upstream_adapter::HTTP_DO,"params":{}},
        {"method":upstream_adapter::WEBSOCKET_OPEN,"params":{}},
        {"method":provider::LIST_PROVIDER_ACCOUNTS,"query":{}},
        {"method":provider::PROVIDER_CREDENTIAL,"query":{}},
        {"method":middleware::http::BODY_CREATE_METHOD,"params":{}}
    ]))
    .await;
    let view = runtime.views(&generation).await.unwrap().remove(0);
    let response = runtime
        .handle(&generation, &view.target, request())
        .await
        .unwrap();
    let mut results: Vec<Value> = serde_json::from_slice(&response.body).unwrap();
    // 越权访问受管上游或中间件后，同一父调用仍可以创建自己的正文资源
    let body: middleware::http::BodyPipe = serde_json::from_value(results.pop().unwrap()).unwrap();
    assert!(!body.handle.is_empty());
    let codes: Vec<_> = results
        .iter()
        .map(|result| result["error"].as_str().unwrap())
        .collect();
    assert_eq!(
        codes,
        [
            "unsupported",
            "unsupported",
            "unsupported",
            "unsupported",
            "invalid_input",
            "permission_denied",
            "permission_denied",
            "permission_denied",
            "permission_denied",
            "permission_denied"
        ]
    );
    drop(generation);
    runtime.shutdown().await;
}

#[tokio::test]
async fn service_names_do_not_dispatch_resource_or_internal_http_callbacks() {
    let http = json!({
        "method":"GET","uri":"/api/admin/queues","version":"HTTP/1.1",
        "settings":null,"headers":[],"body":{"kind":"empty"}
    });
    let service = json!({"operation":middleware::http::DISPATCH_METHOD,"input":http});
    let (_cache, runtime, generation) = setup(json!([
        {"method":services::CALL_METHOD,"params":service},
        {"method":services::CALL_METHOD,"params":{"operation":provider::ENDPOINT_READ,"input":{}}},
        {"method":services::CALL_METHOD,"params":service,"body":"unexpected"},
        {"method":"host.services.call.extra","params":service},
        {"method":middleware::http::DISPATCH_METHOD,"params":http},
        {"method":provider::ENDPOINT_READ,"params":{}}
    ]))
    .await;
    let registry = Arc::new(Registry::new(Arc::new(|| None)));
    runtime.bind_services(&registry).unwrap();
    let view = runtime.views(&generation).await.unwrap().remove(0);
    let response = runtime
        .handle(&generation, &view.target, request())
        .await
        .unwrap();
    let results: Vec<Value> = serde_json::from_slice(&response.body).unwrap();
    for reply in &results[..2] {
        let result: services::Response = serde_json::from_value(reply.clone()).unwrap();
        assert_eq!(result.unwrap_err().kind, "not_found");
    }
    // 同一父调用内，未绑定 HTTP 端口和缺少端点资源分别保留各自的回调错误
    assert_eq!(
        &results[2..],
        &[
            json!({"error":"invalid_input"}),
            json!({"error":"unsupported"}),
            json!({"error":"fault"}),
            json!({"error":"permission_denied"}),
        ]
    );
    drop(generation);
    runtime.shutdown().await;
}

async fn receive_request(listener: &TcpListener) -> TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(&mut socket);
    let mut line = Vec::new();
    loop {
        line.clear();
        assert!(reader.read_until(b'\n', &mut line).await.unwrap() > 0);
        if line == b"\r\n" {
            return socket;
        }
    }
}

#[tokio::test]
async fn cancelling_management_releases_the_open_http_body_and_the_pending_send() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let query = json!({
        "method":host::HTTP_DO_STREAM,
        "params":{"method":"GET","url":format!("http://{}/",listener.local_addr().unwrap())}
    });
    let (_cache, runtime, generation) = setup(json!([query, query])).await;
    let view = runtime.views(&generation).await.unwrap().remove(0);
    tokio::time::timeout(Duration::from_secs(5), async {
        // 首次回调只交付响应头，下一次回调发出后再撤销父调用
        let (mut body, mut pending) = tokio::select! {
            _ = runtime.handle(&generation, &view.target, request()) => panic!("管理调用过早结束"),
            sockets = async {
                let mut body = receive_request(&listener).await;
                body.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n").await.unwrap();
                (body, receive_request(&listener).await)
            } => sockets,
        };
        assert_eq!(body.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(pending.read(&mut [0]).await.unwrap(), 0);
    })
    .await
    .expect("父调用取消后应及时关闭两个连接");
    drop(generation);
    runtime.shutdown().await;
}
