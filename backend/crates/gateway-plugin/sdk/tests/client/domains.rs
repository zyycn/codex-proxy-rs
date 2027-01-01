//! 领域调用复用同一会话，保留各自载荷、版本和失败语义

use super::session::{receive, reply_callback, send_call, send_control, shutdown, start_session};
use gateway_plugin_sdk::{
    ErrorCode, Message, PluginFault,
    call::{host, key_budgets, services},
    client::{CallFuture, CallReply, PluginCall, PluginHandler},
};
use serde_json::{Value, json};

struct DomainHandler;

impl PluginHandler for DomainHandler {
    fn call(&self, call: PluginCall) -> CallFuture<'_> {
        Box::pin(async move {
            let host = &call.host;
            match call.method.as_str() {
                "keys" => {
                    let keys = host.keys();
                    let page = keys
                        .list(host::KeyListRequest {
                            cursor: None,
                            limit: 1,
                        })
                        .await?;
                    keys.get_budget(key_budgets::GetKeyBudgetRequest {
                        client_key_id: page.keys.into_iter().next().unwrap().id,
                    })
                    .await?;
                    panic!("二进制结果携带非空控制参数时应失败");
                }
                "credentials" => {
                    let saved = host
                        .credentials()
                        .get(host::AuthGetRequest {
                            account_id: "acct".into(),
                        })
                        .await?;
                    host.credentials()
                        .save(host::AuthSaveRequest::Replace {
                            account_id: saved.account_id,
                            credential_revision: saved.credential_revision,
                            facts: saved.facts,
                        })
                        .await?;
                }
                "services" => {
                    assert!(host.settings().api_key_exists().await.unwrap());
                    let error = host
                        .accounts()
                        .set_reset_credit_automation(("acct".into(), true))
                        .await
                        .unwrap_err();
                    return Ok(CallReply::unary(json!(error), vec![]));
                }
                "state" => {
                    let lookup = host
                        .affinity()
                        .lookup(host::AffinityLookupRequest {
                            provider: "openai".into(),
                            key: "fixture".into(),
                        })
                        .await?;
                    assert!(lookup.account_id.is_none());
                    let log = host
                        .logs()
                        .record(host::LogRequest {
                            event: "no_affinity".into(),
                            level: host::LogLevel::Info,
                            fields: Default::default(),
                        })
                        .await?;
                    assert!(!log.recorded);
                    host.state()
                        .put(host::StatePutRequest {
                            namespace: "cache".into(),
                            key: "fixture".into(),
                            value: Value::Null,
                            expected_version: Some(9),
                        })
                        .await?;
                }
                _ => unreachable!(),
            }
            panic!("冲突应返回原始错误")
        })
    }
}

#[tokio::test]
async fn key_directory_and_budget_use_distinct_encodings_on_the_same_domain() {
    let (mut peer, task) = start_session(DomainHandler).await;
    send_call(&mut peer, 1, "keys", json!({}), vec![]).await;
    let list = reply_callback(
        &mut peer,
        host::KEYS_LIST,
        json!({"keys":[{"id":"key_one","name":"one","enabled":true}],"next_cursor":null}),
        vec![],
    )
    .await;
    assert!(list.payload.is_empty());
    assert!(
        matches!(list.message, Message::Callback { parent_id: 1, params, .. }
        if params == json!({"cursor":null,"limit":1}))
    );

    let budget = reply_callback(
        &mut peer,
        key_budgets::GET,
        json!({"unexpected":true}),
        serde_json::to_vec(&key_budgets::KeyBudget {
            client_key_id: "key_one".into(),
            daily_limit_usd: "10".into(),
            weekly_limit_usd: "70".into(),
            daily_used_usd: "0".into(),
            weekly_used_usd: "0".into(),
            daily_resets_at_ms: None,
            weekly_resets_at_ms: None,
        })
        .unwrap(),
    )
    .await;
    assert!(
        matches!(budget.message, Message::Callback { parent_id: 1, params, .. }
        if params == json!({}))
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&budget.payload).unwrap(),
        json!({"client_key_id":"key_one"})
    );
    assert!(
        matches!(receive(&mut peer).await.message, Message::Error { id: 1, error }
        if error.code == ErrorCode::InvalidInput)
    );
    shutdown(&mut peer, task).await;
}

#[tokio::test]
async fn credentials_use_payload_only_and_keep_revision_on_conflict() {
    let (mut peer, task) = start_session(DomainHandler).await;
    send_call(&mut peer, 1, "credentials", json!({}), vec![]).await;
    let credential = json!({
        "account_id":"acct","provider_id":"openai","credential_revision":7,
        "facts":{"name":"fixture","authentication_kind":"test","material":{"fixture":true}}
    });
    let get = reply_callback(
        &mut peer,
        host::AUTH_GET,
        json!({}),
        serde_json::to_vec(&credential).unwrap(),
    )
    .await;
    assert!(matches!(get.message,Message::Callback{parent_id:1,params,..} if params==json!({})));
    assert_eq!(
        serde_json::from_slice::<Value>(&get.payload).unwrap(),
        json!({"account_id":"acct"})
    );
    let save = receive(&mut peer).await;
    let Message::Callback {
        id,
        parent_id: 1,
        method,
        params,
    } = save.message
    else {
        panic!("应按版本保存凭据")
    };
    assert_eq!(method, host::AUTH_SAVE);
    assert_eq!(params, json!({}));
    let body: Value = serde_json::from_slice(&save.payload).unwrap();
    assert_eq!(body["action"], "replace");
    assert_eq!(body["credential_revision"], 7);
    assert_eq!(body["facts"]["material"], json!({"fixture":true}));
    let conflict = PluginFault::new(ErrorCode::Conflict, "stale credential");
    send_control(
        &mut peer,
        Message::Error {
            id,
            error: conflict.clone(),
        },
    )
    .await;
    assert!(
        matches!(receive(&mut peer).await.message,Message::Error{id:1,error} if error==conflict)
    );
    shutdown(&mut peer, task).await;
}

#[tokio::test]
async fn public_services_dispatch_once_and_keep_failure_details() {
    let (mut peer, task) = start_session(DomainHandler).await;
    send_call(&mut peer, 1, "services", json!({}), vec![]).await;
    let rejection = json!({"kind":"conflict","message":"stale revision","details":{"version":9}});
    for (operation, input, result) in [
        (
            "settings.admin_api_key_exists",
            Value::Null,
            json!({"Ok":true}),
        ),
        (
            "accounts.set_reset_credit_automation",
            json!(["acct", true]),
            json!({"Err":rejection}),
        ),
    ] {
        let request = reply_callback(&mut peer, services::CALL_METHOD, result, vec![]).await;
        assert!(request.payload.is_empty());
        assert!(
            matches!(request.message,Message::Callback{parent_id:1,params,..} if params==json!({"operation":operation,"input":input}))
        );
    }
    assert!(
        matches!(receive(&mut peer).await.message,Message::Result{id:1,result} if result==rejection)
    );
    shutdown(&mut peer, task).await;
}

#[tokio::test]
async fn affinity_miss_and_dropped_log_do_not_replay_before_versioned_state_write() {
    let (mut peer, task) = start_session(DomainHandler).await;
    send_call(&mut peer, 1, "state", json!({}), vec![]).await;
    reply_callback(
        &mut peer,
        host::AFFINITY_LOOKUP,
        json!({"account_id":null}),
        vec![],
    )
    .await;
    reply_callback(&mut peer, host::LOG, json!({"recorded":false}), vec![]).await;
    let write = receive(&mut peer).await;
    let Message::Callback {
        id,
        parent_id: 1,
        method,
        params,
    } = write.message
    else {
        panic!("应按版本写入私有状态")
    };
    assert_eq!(method, host::STATE_PUT);
    assert!(write.payload.is_empty());
    assert_eq!(
        params,
        json!({"namespace":"cache","key":"fixture","value":null,"expected_version":9})
    );
    let conflict = PluginFault::new(ErrorCode::Conflict, "stale state");
    send_control(
        &mut peer,
        Message::Error {
            id,
            error: conflict.clone(),
        },
    )
    .await;
    assert!(
        matches!(receive(&mut peer).await.message,Message::Error{id:1,error} if error==conflict)
    );
    shutdown(&mut peer, task).await;
}
