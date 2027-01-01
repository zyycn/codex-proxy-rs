//! 验证端点独立注册、输入按需读取与二进制响应流

use super::*;
use gateway_plugin_sdk::{
    Manifest,
    call::provider::{
        ENDPOINT_READ, EndpointChunk, EndpointEvent, EndpointRequest, ProviderRegistration,
        SERVE_METHOD,
    },
    client::{Empty, ResponseStream},
};

fn registration() -> ProviderRegistration {
    serde_json::from_value(json!({
        "provider_id":"p-team", "display_name":"Team", "protocol":"team",
        "endpoints":[{"method":"POST","path":"/v1/echo","operation":"team.echo"}]
    }))
    .unwrap()
}

fn request() -> Vec<u8> {
    let request: EndpointRequest = serde_json::from_value(json!({
        "provider_id":"p-team", "operation":"team.echo", "method":"POST","path":"/v1/echo",
        "parameters":{}, "headers":[], "client_key_id":"key", "streaming":true
    }))
    .unwrap();
    request.encode(vec![255, 0]).unwrap()
}

fn manifest() -> Manifest {
    Manifest::from_author_slice(&author_manifest(json!({"provider":{}}), json!([]))).unwrap()
}

#[test]
fn endpoints_coexist_with_standard_execution_and_require_registration() {
    let serve = |_| async { unreachable!() };
    let builder = || PluginBuilder::from_manifest(manifest()).unwrap();
    let missing_serve = builder()
        .provider(registration(), |_| async { unreachable!() })
        .unwrap()
        .build();
    assert!(matches!(
        missing_serve,
        Err(AuthorError::MissingMethod("provider.serve"))
    ));
    let partial = builder().provider_endpoints(serve).unwrap().build();
    assert!(matches!(
        partial,
        Err(AuthorError::MissingMethod("provider.register"))
    ));
    let both = builder()
        .provider(registration(), |_| async { unreachable!() })
        .unwrap()
        .provider_endpoints(serve)
        .unwrap();
    assert!(both.build().is_ok());
    let duplicate = builder()
        .provider_endpoints(serve)
        .unwrap()
        .provider_endpoints(serve);
    assert!(matches!(
        duplicate,
        Err(AuthorError::Method("provider.serve"))
    ));
}

async fn reply_read(host: &mut HostPeer, parent: u64, result: Value, payload: Vec<u8>) {
    let frame = receive(host).await;
    let Message::Callback {
        id,
        method,
        params,
        parent_id,
    } = frame.message
    else {
        panic!("端点应按需读取输入")
    };
    assert_eq!(method, ENDPOINT_READ);
    assert_eq!(parent_id, parent);
    assert_eq!(params, json!({}));
    assert!(frame.payload.is_empty());
    write_frame(
        &mut host.writer,
        &Frame {
            message: Message::Result { id, result },
            payload,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn endpoint_only_session_relays_input_and_rejects_invalid_callback_without_replay() {
    let manifest = manifest();
    let contributions = manifest.contributes.clone();
    let plugin = PluginBuilder::from_manifest(manifest)
        .unwrap()
        .provider_registration(registration())
        .unwrap()
        .provider_endpoints(|call| async move {
            assert_eq!(call.request.operation.as_str(), "team.echo");
            assert!(call.request.account.is_none() && call.request.streaming);
            assert_eq!(call.payload, [255, 0]);
            let mut events = Vec::new();
            while let Some(chunk) = call.host.endpoints().read().await? {
                events.push(EndpointEvent::Chunk(chunk).encode().unwrap());
            }
            events.push(
                EndpointEvent::complete()
                    .report_cost_usd("0")
                    .unwrap()
                    .encode()
                    .unwrap(),
            );
            Ok(TypedReply::new(Empty {}).with_stream(ResponseStream::from_chunks(events)))
        })
        .unwrap()
        .build()
        .unwrap();
    let (mut host, task) = start_session(plugin, contributions).await;
    send_call(
        &mut host,
        1,
        "provider.register",
        Stage::Registration,
        json!({}),
        vec![],
    )
    .await;
    let (_, declaration) = unwrap_result(receive(&mut host).await, 1);
    let installed: ProviderRegistration = serde_json::from_slice(&declaration).unwrap();
    assert_eq!(installed.endpoints, registration().endpoints);
    send_call(
        &mut host,
        3,
        SERVE_METHOD,
        Stage::Registration,
        json!({}),
        request(),
    )
    .await;
    assert_invalid_input(receive(&mut host).await, 3);
    for (id, result, payload) in [(5, json!({}), vec![1]), (7, json!({"extra":true}), vec![])] {
        send_call(
            &mut host,
            id,
            SERVE_METHOD,
            Stage::Upstream,
            json!({}),
            request(),
        )
        .await;
        reply_read(&mut host, id, result, payload).await;
        assert_invalid_input(receive(&mut host).await, id);
    }
    send_call(
        &mut host,
        9,
        SERVE_METHOD,
        Stage::Upstream,
        json!({}),
        request(),
    )
    .await;
    let chunks = [
        EndpointChunk::Data(vec![]),
        EndpointChunk::Data(vec![1, 0, 255]),
    ];
    for chunk in &chunks {
        reply_read(&mut host, 9, json!({}), chunk.clone().encode().unwrap()).await;
    }
    reply_read(&mut host, 9, json!({}), vec![]).await;
    write_frame(
        &mut host.writer,
        &Frame::control(Message::Credit {
            id: 9,
            bytes: 4096,
            frames: 3,
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        unwrap_result(receive(&mut host).await, 9),
        (json!({}), vec![])
    );
    for chunk in chunks {
        let frame = receive(&mut host).await;
        assert!(matches!(frame.message, Message::Stream { id: 9, .. }));
        assert!(EndpointEvent::decode(&frame.payload).unwrap() == EndpointEvent::Chunk(chunk));
    }
    let completed = EndpointEvent::decode(&receive(&mut host).await.payload).unwrap();
    assert!(
        matches!(completed, EndpointEvent::Complete { cost_usd: Some(cost), .. } if cost == "0")
    );
    assert!(matches!(
        receive(&mut host).await.message,
        Message::End { id: 9, error: None }
    ));
    shutdown(&mut host, task).await;
}
