//! 独立平台管理回调共享父调用，材料只走二进制载荷，版本冲突不代为重试

use std::time::Duration;

use super::session::{context, receive, reply_callback, send_control, shutdown, start_session};
use gateway_plugin_sdk::{
    CallContext, ErrorCode, Message, PluginFault, Stage,
    call::provider::{
        ChangeProviderGroups, DeleteProviderAccount, ProviderCredentialRequest,
        PublishProviderModels, SaveProviderAccount,
    },
    client::{CallFuture, CallReply, PluginCall, PluginHandler, methods},
};
use serde_json::{Value, json};

struct ManageProvider;

impl PluginHandler for ManageProvider {
    fn call(&self, call: PluginCall) -> CallFuture<'_> {
        Box::pin(async move {
            let host = call.host;
            let account = host
                .accounts()
                .list_provider_accounts()
                .await?
                .pop()
                .unwrap();
            let mut credential = host
                .credentials()
                .provider_credential(ProviderCredentialRequest {
                    account_id: account.account_id,
                    credential_revision: account.credential_revision,
                })
                .await?;
            assert_eq!(credential.material["token"], "fixture");
            credential.material["token"] = json!("renewed");
            let saved = host
                .accounts()
                .save_provider_account(SaveProviderAccount {
                    resource_key: account.resource_key,
                    name: account.name,
                    enabled: account.enabled,
                    authentication_kind: account.authentication_kind,
                    max_concurrency: account.max_concurrency,
                    requests_per_minute: account.requests_per_minute,
                    proxy_id: account.proxy_id,
                    expires_at_ms: account.expires_at_ms,
                    unavailable_until_ms: None,
                    expected_revision: Some(account.revision),
                    credential: Some(credential),
                })
                .await?;
            assert_eq!(saved.credential_revision, 3);
            let group = host.groups().list_provider_groups().await?.pop().unwrap();
            assert_eq!(group.key_count, 3);
            let linked = host
                .groups()
                .change_provider_groups(ChangeProviderGroups {
                    account_id: saved.account_id,
                    expected_revision: saved.revision,
                    group_ids: vec![group.id],
                })
                .await?;
            assert_eq!(linked.group_ids, ["group"]);
            assert_eq!(linked.credential_revision, saved.credential_revision);
            let catalog = host.models().provider_models().await?;
            let published = host
                .models()
                .publish_provider_models(PublishProviderModels {
                    expected_revision: catalog.revision,
                    models: vec![],
                })
                .await?;
            assert_eq!(published.revision, 5);
            assert!(published.models.is_empty());
            host.accounts()
                .delete_provider_account(DeleteProviderAccount {
                    account_id: linked.account_id,
                    expected_revision: linked.revision,
                })
                .await?;
            Ok(CallReply::unary(json!({}), vec![]))
        })
    }
}

#[tokio::test]
async fn typed_management_preserves_ownership_revisions_and_stops_on_conflict() {
    let (mut peer, task) = start_session(ManageProvider).await;
    send_control(
        &mut peer,
        Message::Call {
            id: 1,
            method: methods::MANAGEMENT_HANDLE.name().into(),
            context: CallContext {
                stage: Stage::Management,
                ..context(1, Duration::from_secs(1))
            },
            params: json!({"method":"POST","path":"/manage","query":""}),
        },
    )
    .await;
    let account = |revision, credential_revision, groups: &[&str]| {
        json!({
            "account_id":"account","resource_key":"test","name":"Demo","enabled":true,
            "authentication_kind":"bearer","credential_revision":credential_revision,"revision":revision,
            "group_ids":groups,"max_concurrency":5,"requests_per_minute":10,
        })
    };
    let credential = json!({"schema_version":1,"material":{"token":"fixture"}});
    let expected_save = json!({
        "resource_key":"test","name":"Demo","enabled":true,"authentication_kind":"bearer",
        "max_concurrency":5,"requests_per_minute":10,"proxy_id":null,"expires_at_ms":null,
        "unavailable_until_ms":null,"expected_revision":7,
        "credential":{"schema_version":1,"material":{"token":"renewed"}}
    });
    for (method, request, reply) in [
        (
            "host.accounts.list_provider_accounts",
            json!({}),
            json!([account(7, 2, &[])]),
        ),
        (
            "host.credentials.provider_credential",
            json!({"account_id":"account","credential_revision":2}),
            credential,
        ),
        (
            "host.accounts.save_provider_account",
            expected_save,
            account(8, 3, &[]),
        ),
        (
            "host.groups.list_provider_groups",
            json!({}),
            json!([{"id":"group","name":"Demo","enabled":true,"key_count":3}]),
        ),
        (
            "host.groups.change_provider_groups",
            json!({"account_id":"account","expected_revision":8,"group_ids":["group"]}),
            account(9, 3, &["group"]),
        ),
        (
            "host.models.provider_models",
            json!({}),
            json!({"revision":4,"models":[{
                "id":"chat","upstream_model":"chat-v2","account_ids":["account"],
                "operations":["generate"],"features":[],"presentation":{}
            }]}),
        ),
        (
            "host.models.publish_provider_models",
            json!({"expected_revision":4,"models":[]}),
            json!({"revision":5,"models":[]}),
        ),
    ] {
        let frame = reply_callback(
            &mut peer,
            method,
            json!({}),
            serde_json::to_vec(&reply).unwrap(),
        )
        .await;
        assert!(matches!(
            frame.message,
            Message::Callback { parent_id: 1, params, .. } if params == json!({})
        ));
        assert_eq!(
            serde_json::from_slice::<Value>(&frame.payload).unwrap(),
            request
        );
    }
    let deletion = receive(&mut peer).await;
    let Message::Callback {
        id,
        method,
        params,
        parent_id: 1,
    } = deletion.message
    else {
        panic!("应按版本删除账号")
    };
    assert_eq!(method, "host.accounts.delete_provider_account");
    assert_eq!(params, json!({}));
    assert_eq!(
        serde_json::from_slice::<Value>(&deletion.payload).unwrap(),
        json!({"account_id":"account","expected_revision":9})
    );
    let conflict = PluginFault::new(ErrorCode::Conflict, "stale account");
    send_control(
        &mut peer,
        Message::Error {
            id,
            error: conflict.clone(),
        },
    )
    .await;
    assert!(matches!(
        receive(&mut peer).await.message,
        Message::Error { id: 1, error } if error == conflict
    ));
    shutdown(&mut peer, task).await;
}
