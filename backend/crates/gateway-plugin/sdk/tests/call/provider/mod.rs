//! 独立平台在无 IO 特性下的目录、端点、执行载荷及资源合同

mod endpoint;

use gateway_plugin_sdk::call::{
    model::{ExecutionEvent, facts::ResponseObservation},
    provider::{
        EndpointAccount, EndpointEvent, OperationId, ProviderCatalog, ProviderCredential,
        ProviderEvent, ProviderPrice, ProviderRegistration, ProviderRequest, SaveProviderAccount,
    },
    upstream_adapter::UpstreamAdapterRequest,
};
use serde_json::json;

#[test]
fn provider_data_shares_one_object_budget_and_preserves_existing_observation() {
    let endpoint = EndpointEvent::complete;
    let standard = || ProviderEvent::new(ExecutionEvent::default());
    let mut event = standard();
    let mut observation = ResponseObservation::new("http_json");
    observation.status_code = Some(202);
    event.observation = Some(observation);
    let mut content = String::from("字\n\"\\");
    let remaining = 32 * 1024 - json!({"k":content}).to_string().len();
    content.push_str(&"x".repeat(remaining));
    let data = json!({"k":content});
    let encoded = endpoint()
        .with_provider_data(data.clone())
        .unwrap()
        .encode()
        .unwrap();
    assert!(matches!(
        EndpointEvent::decode(&encoded).unwrap(),
        EndpointEvent::Complete { provider_data: Some(actual), .. } if *actual == data
    ));
    let encoded = event
        .report_cost_usd("0")
        .with_provider_data(data.clone())
        .unwrap()
        .encode()
        .unwrap();
    let decoded = ProviderEvent::decode(&encoded).unwrap();
    let observation = decoded.observation.unwrap();
    assert_eq!(observation.transport, "http_json");
    assert_eq!(observation.status_code, Some(202));
    assert_eq!(observation.provider_metadata.unwrap(), data.to_string());
    assert_eq!(decoded.cost_usd.as_deref(), Some("0"));
    for invalid in [
        json!(null),
        json!([]),
        json!("x"),
        json!({"k": content + "x"}),
    ] {
        assert!(endpoint().with_provider_data(invalid.clone()).is_err());
        assert!(standard().with_provider_data(invalid.clone()).is_err());
        let direct = EndpointEvent::Complete {
            cost_usd: None,
            binding: None,
            bound_response: None,
            usage: None,
            provider_data: Some(Box::new(invalid)),
        };
        assert!(direct.encode().is_err());
    }
}

#[test]
fn operation_identifiers_use_the_same_validation_in_rust_and_json() {
    for valid in [
        "team.expand:V2",
        " 生成 v2 ",
        &"名".repeat(42),
        &"a".repeat(128),
    ] {
        let id = OperationId::new(valid).unwrap();
        assert_eq!(serde_json::to_value(&id).unwrap(), valid);
        assert_eq!(
            serde_json::from_value::<OperationId>(json!(valid)).unwrap(),
            id
        );
    }
    for invalid in [
        "",
        " ",
        "　",
        "\n",
        "team\u{7f}",
        &"名".repeat(43),
        &"a".repeat(129),
    ] {
        assert!(OperationId::new(invalid).is_err());
        assert!(serde_json::from_value::<OperationId>(json!(invalid)).is_err());
    }
    assert!(serde_json::from_value::<OperationId>(json!(["custom"])).is_err());
}

#[test]
fn endpoint_declarations_preserve_model_scope_and_account_selection() {
    let source = json!({
        "provider_id":"p-team","display_name":"Team","protocol":"team",
        "endpoints":[
            {"method":"GET","path":"/v1/jobs","operation":"jobs.list"},
            {"method":"POST","path":"/v1/jobs","operation":"jobs.create","model":"$model",
             "account":"schedule","price":{"kind":"plugin","configuration":{"unit":"0.01"}}},
            {"method":"GET","path":"/v1/jobs/{id}","operation":"jobs.watch","websocket":true,
             "account":{"bound":{"parameter":"id"}}}
        ]
    });
    let registration: ProviderRegistration = serde_json::from_value(source.clone()).unwrap();
    assert!(registration.models.is_empty() && registration.authentication_kinds.is_empty());
    let entries = &registration.endpoints;
    assert_eq!(entries[0].account, EndpointAccount::None);
    assert!(!entries[0].websocket && entries[0].model.is_none() && entries[0].price.is_none());
    assert_eq!(entries[1].account, EndpointAccount::Schedule);
    assert_eq!(entries[1].model.as_deref(), Some("$model"));
    assert!(entries[2].websocket);
    assert_eq!(
        entries[2].account,
        EndpointAccount::Bound {
            parameter: "id".into()
        }
    );
    assert_eq!(
        serde_json::to_value(&entries[2].account).unwrap(),
        source["endpoints"][2]["account"]
    );
    let mut invalid = source;
    invalid["endpoints"][2]["account"] = json!({"bound":{}});
    assert!(serde_json::from_value::<ProviderRegistration>(invalid).is_err());
}

#[test]
fn request_preserves_ordered_headers_and_body_and_rejects_adapter_identity() {
    let headers = vec![
        ("x-demo".to_owned(), vec![0, 255]),
        ("x-demo".to_owned(), vec![1]),
    ];
    let request = ProviderRequest {
        provider_id: "p-team".into(),
        operation: OperationId::new(OperationId::SEARCH).unwrap(),
        upstream_model: "chat-v2".into(),
        client_key_id: "key".into(),
        account_id: "account".into(),
        credential_revision: 7,
        authentication_kind: "team-custom".into(),
        credential: ProviderCredential {
            schema_version: 7,
            material: json!({"region":"local","handles":[1,2]}),
        },
        price: None,
        protocol: "team-protocol".into(),
        client_transport: "http_sse".into(),
        fast_mode: "disabled".into(),
        request_elapsed_ms: 124,
        headers: headers.clone(),
    };
    let wire = request.encode(vec![2, 0, 255]).unwrap();
    let (metadata, body) = ProviderRequest::decode(&wire).unwrap();
    assert_eq!(metadata.headers, headers);
    assert_eq!(metadata.provider_id, "p-team");
    assert_eq!(metadata.operation.as_str(), OperationId::SEARCH);
    assert_eq!(metadata.authentication_kind, "team-custom");
    assert_eq!(metadata.credential.schema_version, 7);
    assert_eq!(metadata.credential.material["handles"], json!([1, 2]));
    assert_eq!(metadata.protocol, "team-protocol");
    assert!(metadata.price.is_none());
    assert_eq!(metadata.upstream_model, "chat-v2");
    assert_eq!(metadata.request_elapsed_ms, 124);
    assert_eq!(body, [2, 0, 255]);
    assert!(UpstreamAdapterRequest::decode(&wire).is_err());
    assert!(ProviderRequest::decode(&wire[..wire.len() - 1]).is_err());
}

#[test]
fn catalog_preserves_account_scope_decimal_precision_and_explicit_withdrawal() {
    let catalog: ProviderCatalog = serde_json::from_value(json!({
        "revision": 5,
        "models": [{
            "id":"chat", "upstream_model":"long-name", "account_ids":["ac_1"],
            "operations":["generate"], "features":["tools"], "max_output_tokens":4096,
            "presentation":{},
            "price":{"kind":"tokens","input_per_million":"0.000123","output_per_million":"2.0001"}
        }]
    }))
    .unwrap();
    let round_trip: ProviderCatalog =
        serde_json::from_slice(&serde_json::to_vec(&catalog).unwrap()).unwrap();
    assert_eq!(round_trip, catalog);
    let model = &round_trip.models[0];
    assert_eq!(model.account_ids, ["ac_1"]);
    assert!(matches!(
        model.price.as_ref(),
        Some(ProviderPrice::Tokens {input_per_million, ..}) if input_per_million == "0.000123"
    ));
    let withdrawn: ProviderCatalog =
        serde_json::from_value(json!({"revision":6,"models":[]})).unwrap();
    assert_eq!(withdrawn.revision, 6);
    assert!(withdrawn.models.is_empty());
}

#[test]
fn independent_execution_accepts_custom_protocol_operations_and_price_configuration() {
    let source = json!({
        "provider_id":"p-team", "display_name":"Team", "authentication_kinds":["team-custom"],
        "protocol":"team-protocol", "models":[{
            "id":"chat","upstream_model":"chat-v2","account_ids":[],
            "operations":["generate","generate_image","search","count_tokens"],
            "features":[], "presentation":{},
            "price":{"kind":"plugin","configuration":{"per_call":"0.25"}}
        }]
    });
    let registration: ProviderRegistration = serde_json::from_value(source.clone()).unwrap();
    assert!(registration.upstream.is_none());
    assert!(
        serde_json::to_value(&registration)
            .unwrap()
            .get("upstream")
            .is_none()
    );
    let model = &registration.models[0];
    assert_eq!(
        model
            .operations
            .iter()
            .map(OperationId::as_str)
            .collect::<Vec<_>>(),
        [
            OperationId::GENERATE,
            OperationId::GENERATE_IMAGE,
            OperationId::SEARCH,
            OperationId::COUNT_TOKENS,
        ]
    );
    assert_eq!(
        serde_json::to_value(&model.price).unwrap(),
        source["models"][0]["price"]
    );
    assert!(registration.endpoints.is_empty());
    super::assert_rejects_unknown_field::<ProviderRegistration>(source.clone());
    let mut managed = source.clone();
    managed["upstream"] = json!({"base_url":"https://example.invalid","transport":"http_json"});
    let registration = serde_json::from_value::<ProviderRegistration>(managed).unwrap();
    assert!(registration.upstream.unwrap().paths.is_empty());
    let mut invalid = source;
    invalid["models"][0]["price"] = json!({"input_per_million":"1","output_per_million":"2"});
    assert!(serde_json::from_value::<ProviderRegistration>(invalid).is_err());
}

#[test]
fn account_updates_distinguish_missing_credentials_and_reject_extra_parameters() {
    let update = json!({
        "resource_key":"test","name":"test","enabled":true,"authentication_kind":"bearer",
        "max_concurrency":4,"requests_per_minute":120,"expected_revision":5
    });
    let request: SaveProviderAccount = serde_json::from_value(update.clone()).unwrap();
    assert!(
        !serde_json::to_value(&request)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("credential")
    );
    super::assert_rejects_unknown_field::<SaveProviderAccount>(update);
    super::assert_rejects_unknown_field::<ProviderCredential>(json!({
        "schema_version":1, "material":{"nested":[1,2]}
    }));
}
