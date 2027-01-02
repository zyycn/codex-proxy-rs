//! 队列快照的内部 HTTP 路径、直接响应、Problem、正文回收和取消

use super::session::{
    HostPeer, receive, reply_callback, send_call, send_control, shutdown, start_session,
};
use gateway_plugin_sdk::{
    ErrorCode, Message, PluginFault,
    call::{
        data,
        middleware::http::{BODY_CLOSE_METHOD, BODY_READ_METHOD, DISPATCH_METHOD},
        services,
    },
    client::{CallFuture, CallReply, PluginCall, PluginHandler},
};
use serde_json::{Value, json};

struct QueueHandler;
impl PluginHandler for QueueHandler {
    fn call(&self, call: PluginCall) -> CallFuture<'_> {
        Box::pin(async move {
            let query = serde_json::from_value(call.params).unwrap();
            if call.method == "inspect" {
                let accounts = call
                    .host
                    .accounts()
                    .facts(data::AccountFactsQuery {
                        provider_id: None,
                        cursor: None,
                        limit: 10,
                    })
                    .await?;
                assert!(accounts.accounts.is_empty());
                assert!(call.host.settings().api_key_exists().await.unwrap());
            }
            let snapshot = call.host.queues().snapshot(query).await?;
            Ok(CallReply::unary(json!(snapshot), Vec::new()))
        })
    }
}

async fn open(host: &mut HostPeer, query: Value, status: u16) {
    send_call(host, 1, "snapshot", query.clone(), vec![]).await;
    dispatch(host, query, status).await;
}

async fn dispatch(host: &mut HostPeer, query: Value, status: u16) {
    let request = reply_callback(
        host,
        DISPATCH_METHOD,
        json!({
            "status": status, "version": "HTTP/1.1", "headers": [], "session":false,
            "body":{"kind":"handle","handle":"queues"}
        }),
        vec![],
    )
    .await;
    let Message::Callback {
        parent_id, params, ..
    } = request.message
    else {
        unreachable!()
    };
    assert_eq!(parent_id, 1);
    assert_eq!(params["uri"], "/api/admin/queues");
    assert_eq!(params["method"], "POST");
    assert_eq!(params["settings"], Value::Null);
    assert_eq!(params["body"], json!({"kind":"bytes"}));
    assert_eq!(
        params["headers"],
        json!([{"name":"content-type","value":"YXBwbGljYXRpb24vanNvbg=="}])
    );
    assert!(params["timeout_ms"].as_u64().unwrap() <= 1000);
    assert_eq!(
        serde_json::from_slice::<Value>(&request.payload).unwrap(),
        query
    );
}

async fn read(host: &mut HostPeer, bytes: &[u8], eof: bool) {
    let request = reply_callback(host, BODY_READ_METHOD, json!({"eof": eof}), bytes.to_vec()).await;
    assert!(
        matches!(request.message, Message::Callback{parent_id: 1, params, ..} if params["handle"] == "queues")
    );
}

fn query() -> Value {
    json!({"accountIds":[],"clientKeyIds":["key_one"]})
}

#[tokio::test]
async fn snapshot_preserves_duplicate_ids_order_and_unknown_counts_across_frames() {
    let (mut host, task) = start_session(QueueHandler).await;
    let query = json!({"accountIds":["acct_b","acct_a","acct_b"], "clientKeyIds":["key_1"]});
    let data = json!({
        "accounts": (["acct_b","acct_a","acct_b"].map(|id| json!({
            "accountId":id,
            "ordinary":{"waiting":null,"inFlight":0},
            "reserved":{"waiting":1,"inFlight":null}
        }))),
        "clientKeys":[{"clientKeyId":"key_1","waiting":0,"inFlight":null}]
    });
    send_call(&mut host, 1, "inspect", query.clone(), vec![]).await;
    let accounts = reply_callback(
        &mut host,
        data::ACCOUNTS_LIST,
        json!({}),
        serde_json::to_vec(&json!({"schema_version":1, "accounts":[], "next_cursor":null}))
            .unwrap(),
    )
    .await;
    assert!(
        matches!(accounts.message, Message::Callback{parent_id:1,params,..} if params==json!({}))
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&accounts.payload).unwrap(),
        json!({"provider_id":null,"cursor":null,"limit":10})
    );
    let settings =
        reply_callback(&mut host, services::CALL_METHOD, json!({"Ok":true}), vec![]).await;
    assert!(
        matches!(settings.message, Message::Callback{parent_id:1,params,..} if params["operation"]=="settings.admin_api_key_exists")
    );
    dispatch(&mut host, query, 200).await;
    let bytes = serde_json::to_vec(&data).unwrap();
    for chunk in bytes.chunks(100) {
        read(&mut host, chunk, false).await;
    }
    reply_callback(
        &mut host,
        BODY_READ_METHOD,
        json!({"eof":false,"trailers":[]}),
        vec![],
    )
    .await;
    read(&mut host, &[], true).await;
    assert!(
        matches!(receive(&mut host).await.message, Message::Result{id: 1, result} if result == data)
    );
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn snapshot_checks_combined_limit_before_dispatch_and_keeps_unavailable_fault() {
    let (mut host, task) = start_session(QueueHandler).await;
    for (id, query) in [
        (1, json!({})),
        (
            3,
            json!({"accountIds":vec!["acct_a";100],"clientKeyIds":vec!["key_a";101]}),
        ),
    ] {
        send_call(&mut host, id, "snapshot", query, vec![]).await;
        assert!(
            matches!(receive(&mut host).await.message, Message::Error{id: parent, error} if parent == id && error.code == ErrorCode::InvalidInput)
        );
    }
    send_call(
        &mut host,
        5,
        "snapshot",
        json!({"accountIds":vec!["acct_a";200]}),
        vec![],
    )
    .await;
    let Message::Callback {
        id,
        parent_id: 5,
        method,
        ..
    } = receive(&mut host).await.message
    else {
        panic!("应分派一次 HTTP 请求")
    };
    assert_eq!(method, DISPATCH_METHOD);
    let error = PluginFault::new(ErrorCode::Fault, "HTTP dispatcher is unavailable");
    send_control(
        &mut host,
        Message::Error {
            id,
            error: error.clone(),
        },
    )
    .await;
    assert!(
        matches!(receive(&mut host).await.message,Message::Error{id:5,error:returned} if returned == error)
    );
    shutdown(&mut host, task).await;
}

async fn snapshot_error(status: u16, body: &Value) -> PluginFault {
    let (mut host, task) = start_session(QueueHandler).await;
    open(&mut host, query(), status).await;
    read(&mut host, &serde_json::to_vec(body).unwrap(), false).await;
    read(&mut host, &[], true).await;
    let Message::Error { id: 1, error } = receive(&mut host).await.message else {
        panic!("错误响应不应被接受或重放")
    };
    assert_eq!(error.http_status, Some(status));
    shutdown(&mut host, task).await;
    error
}

#[tokio::test]
async fn snapshot_preserves_problem_details_after_eof() {
    for (status, problem) in [
        (
            422,
            json!({
                "type":"/problems/validation", "title":"Validation failed", "status":422,
                "errors":[{"pointer":"/clientKeyIds","type":"/problems/validation/invalid"}]
            }),
        ),
        (
            400,
            json!({
                "type":"/problems/usage/queue-selection-invalid", "title":"Invalid queue query size",
                "status":400, "params":{"limit":200}
            }),
        ),
        (
            503,
            json!({
                "type":"/problems/common/service-unavailable", "title":"Service unavailable", "status":503
            }),
        ),
    ] {
        let error = snapshot_error(status, &problem).await;
        assert_eq!(error.code, ErrorCode::Rejected);
        assert_eq!(error.message, problem["title"].as_str().unwrap());
        assert_eq!(error.details, Some(problem));
    }
}

#[tokio::test]
async fn snapshot_rejects_mismatched_status_and_malformed_responses() {
    let snapshot =
        json!({"accounts":[],"clientKeys":[{"clientKeyId":"key_one","waiting":1,"inFlight":0}]});
    let problem = json!({
        "type":"/problems/common/service-unavailable", "title":"Service unavailable", "status":503
    });
    for (status, body) in [
        (503, snapshot),
        (200, problem.clone()),
        (400, problem),
        (503, json!({"title":"Missing type","status":503})),
        (
            503,
            json!({"type":"/problems/","title":"Missing type","status":503}),
        ),
        (
            503,
            json!({"type":"/problems/common/service-unavailable","title":"Service unavailable","status":503,"params":[]}),
        ),
        (
            503,
            json!({"type":"/problems/common/service-unavailable","title":" ","status":503}),
        ),
        (
            422,
            json!({"type":"/problems/validation","title":"Validation failed","status":422,"errors":[]}),
        ),
        (200, Value::Null),
        (200, json!({"accounts":[],"clientKeys":[]})),
        (
            200,
            json!({"accounts":[],"clientKeys":[{"clientKeyId":"key_one","waiting":1}]}),
        ),
    ] {
        let error = snapshot_error(status, &body).await;
        assert_eq!(error.code, ErrorCode::Fault);
        assert!(error.details.is_none());
    }
}

#[tokio::test]
async fn snapshot_closes_unfinished_body_once_and_preserves_read_failure() {
    let (mut host, task) = start_session(QueueHandler).await;
    open(&mut host, query(), 200).await;
    let Message::Callback { id, method, .. } = receive(&mut host).await.message else {
        panic!("应读取正文")
    };
    assert_eq!(method, BODY_READ_METHOD);
    let failure = PluginFault::new(ErrorCode::Timeout, "read timed out");
    send_control(
        &mut host,
        Message::Error {
            id,
            error: failure.clone(),
        },
    )
    .await;
    let Message::Callback {
        id, method, params, ..
    } = receive(&mut host).await.message
    else {
        panic!("应关闭正文")
    };
    assert_eq!(method, BODY_CLOSE_METHOD);
    assert_eq!(params["handle"], "queues");
    send_control(
        &mut host,
        Message::Error {
            id,
            error: PluginFault::new(ErrorCode::Fault, "already closed"),
        },
    )
    .await;
    assert!(
        matches!(receive(&mut host).await.message, Message::Error{id:1,error} if error == failure)
    );
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn snapshot_releases_body_on_overflow() {
    let (mut host, task) = start_session(QueueHandler).await;
    open(&mut host, query(), 200).await;
    read(&mut host, &vec![0; 256 * 1024], false).await;
    read(&mut host, b"x", false).await;
    reply_callback(&mut host, BODY_CLOSE_METHOD, json!({}), vec![]).await;
    assert!(
        matches!(receive(&mut host).await.message,Message::Error{id:1,error} if error.code == ErrorCode::Capacity)
    );
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn cancelling_parent_during_body_read_ignores_a_late_reply() {
    let (mut host, task) = start_session(QueueHandler).await;
    open(&mut host, query(), 200).await;
    let Message::Callback { id, method, .. } = receive(&mut host).await.message else {
        panic!("应读取正文")
    };
    assert_eq!(method, BODY_READ_METHOD);
    send_control(&mut host, Message::Cancel { id: 1 }).await;
    assert!(matches!(
        receive(&mut host).await.message,
        Message::Cancelled { id: 1 }
    ));
    send_control(
        &mut host,
        Message::Result {
            id,
            result: json!({"eof":true}),
        },
    )
    .await;
    send_call(&mut host, 3, "snapshot", json!({}), vec![]).await;
    assert!(
        matches!(receive(&mut host).await.message,Message::Error{id:3,error} if error.code == ErrorCode::InvalidInput)
    );
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn missing_queue_route_reports_unavailability_after_consuming_the_body() {
    let (mut host, task) = start_session(QueueHandler).await;
    open(&mut host, query(), 404).await;
    read(&mut host, b"Not Found", false).await;
    read(&mut host, &[], true).await;
    let Message::Error { id: 1, error } = receive(&mut host).await.message else {
        panic!("路由缺失应报告不可用")
    };
    assert_eq!(error.http_status, Some(404));
    assert!(error.message.contains("不可用"));
    shutdown(&mut host, task).await;
}
