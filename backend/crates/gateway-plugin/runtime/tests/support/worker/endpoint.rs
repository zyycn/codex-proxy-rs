//! 用公开 SDK 接收独立端点调用，按宿主给出的流量额度逐块回传

use gateway_plugin_sdk::{
    ErrorCode, Message, PluginFault,
    call::provider::{ENDPOINT_READ, EndpointChunk, EndpointEvent, EndpointRequest},
};
use serde_json::json;

use super::Peer;

impl Peer {
    async fn endpoint_event(&self, id: u64, sequence: &mut u64, event: EndpointEvent) {
        self.send_event(id, sequence, &event.encode().unwrap())
            .await;
    }

    pub(super) async fn serve_endpoint(&self, id: u64, payload: &[u8]) -> Result<(), PluginFault> {
        let (request, body) = EndpointRequest::decode(payload).unwrap();
        let response = &self.configuration["endpoint_results"][request.operation.as_str()];
        self.append_observation_marker("endpoint_marker", &json!({
            "operation":request.operation,
            "provider":request.provider_id,
            "method":request.method,
            "path":request.path,
            "parameters":request.parameters,
            "query":request.query,
            "test_headers":request.headers.iter()
                .filter(|(name,_)|name.eq_ignore_ascii_case("x-test"))
                .map(|(_, value)|value).collect::<Vec<_>>(),
            "key":request.client_key_id,
            "model":request.upstream_model,
            "account":request.account.as_ref().map(|a|&a.account_id),
            "credential_matches":request.account.as_ref().map(|a| {
                a.credential.schema_version == 1 && a.credential.material == json!({"token":"provider-test-token"})
            }),
            "streaming":request.streaming,
            "websocket":request.websocket,
            "price":request.price,
        }));
        if response["exit"] == true {
            std::process::exit(9);
        }
        self.send(
            Message::Result {
                id,
                result: json!({}),
            },
            vec![],
        )
        .await;
        let mut sequence = 0;
        for probe in response["probes"].as_array().into_iter().flatten() {
            let error = self
                .callback_payload(
                    id,
                    probe["method"].as_str().unwrap(),
                    probe["params"].clone(),
                    probe["body"]
                        .as_str()
                        .unwrap_or_default()
                        .as_bytes()
                        .to_vec(),
                )
                .await
                .unwrap_err();
            assert_eq!(json!(error.code), probe["expected_error_code"]);
        }
        let defer = response["defer"] == true;
        let headers = || {
            response["headers"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|pair| {
                    (
                        pair[0].as_str().unwrap().to_owned(),
                        pair[1].as_str().unwrap().as_bytes().to_vec(),
                    )
                })
                .collect()
        };
        if !defer && let Some(status) = response["status"].as_u64() {
            self.endpoint_event(
                id,
                &mut sequence,
                EndpointEvent::Head {
                    status: u16::try_from(status).unwrap(),
                    headers: headers(),
                },
            )
            .await;
        }
        if !defer && let Some(text) = response["body"].as_str() {
            self.endpoint_event(
                id,
                &mut sequence,
                EndpointEvent::Chunk(EndpointChunk::Data(text.as_bytes().to_vec())),
            )
            .await;
        }
        if response["echo"] == true {
            if !body.is_empty() {
                self.endpoint_event(
                    id,
                    &mut sequence,
                    EndpointEvent::Chunk(EndpointChunk::Data(body)),
                )
                .await;
            }
            if request.streaming {
                loop {
                    let (metadata, payload) = self
                        .callback_payload(id, ENDPOINT_READ, json!({}), vec![])
                        .await?;
                    assert_eq!(metadata, json!({}));
                    if payload.is_empty() {
                        break;
                    }
                    let chunk = EndpointChunk::decode(&payload).unwrap();
                    self.endpoint_event(id, &mut sequence, EndpointEvent::Chunk(chunk))
                        .await;
                }
            }
        }
        if let Some(signal) = response["exit_signal"].as_str() {
            while !std::path::Path::new(signal).exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            std::process::exit(9);
        }
        let mut complete = EndpointEvent::Complete {
            bound_response: None,
            cost_usd: response["cost_usd"].as_str().map(str::to_owned),
            binding: response
                .get("binding")
                .map(|binding| serde_json::from_value(binding.clone()).unwrap()),
            provider_data: response.get("provider_data").cloned().map(Box::new),
            usage: response
                .get("usage")
                .map(|usage| serde_json::from_value(usage.clone()).unwrap()),
        };
        if defer {
            complete = complete
                .with_bound_response(
                    u16::try_from(response["status"].as_u64().unwrap()).unwrap(),
                    headers(),
                    response["body"].as_str().unwrap().as_bytes().to_vec(),
                )
                .unwrap();
        }
        self.endpoint_event(id, &mut sequence, complete).await;
        if response["hold_end"] == true {
            std::future::pending::<()>().await;
        }
        if response["exit_after_complete"] == true {
            std::process::exit(9);
        }
        if response["after_complete"] == true {
            self.endpoint_event(
                id,
                &mut sequence,
                EndpointEvent::Chunk(EndpointChunk::Data(vec![1])),
            )
            .await;
        }
        let error = (response["tail_error"] == true)
            .then(|| PluginFault::new(ErrorCode::Fault, "fixture terminal fault"));
        self.send(Message::End { id, error }, vec![]).await;
        Ok(())
    }
}
