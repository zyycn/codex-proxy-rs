//! 独立平台在无 IO 特性下的目录、执行载荷及受限资源合同

use gateway_plugin_sdk::call::{
    provider::{
        ProviderCatalog, ProviderCredential, ProviderOperation, ProviderPrice,
        ProviderRegistration, ProviderRequest, SaveProviderAccount,
    },
    upstream_adapter::UpstreamAdapterRequest,
};
use serde_json::json;

#[test]
fn request_preserves_ordered_headers_and_body_and_rejects_adapter_identity() {
    let headers = vec![
        ("x-demo".to_owned(), vec![0, 255]),
        ("x-demo".to_owned(), vec![1]),
    ];
    let request = ProviderRequest {
        provider_id: "p-team".into(),
        operation: ProviderOperation::Search,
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
    assert_eq!(metadata.operation, ProviderOperation::Search);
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
        model.operations,
        [
            ProviderOperation::Generate,
            ProviderOperation::GenerateImage,
            ProviderOperation::Search,
            ProviderOperation::CountTokens,
        ]
    );
    assert_eq!(
        serde_json::to_value(&model.price).unwrap(),
        source["models"][0]["price"]
    );
    let mut invalid = source.clone();
    invalid["base_url"] = json!("https://example.invalid");
    assert!(serde_json::from_value::<ProviderRegistration>(invalid).is_err());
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
