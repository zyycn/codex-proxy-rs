//! 验证外部价格源的 Provider 选择、免费价格与无效文档拒绝

use gateway_admin::ports::pricing::{
    ExternalPrices, PricingCatalogSource, PricingSourceModel, PricingSourceScope,
};
use gateway_host::pricing;
use serde_json::json;

fn decode_catalog(body: &[u8]) -> Result<ExternalPrices, gateway_admin::model::AdminError> {
    pricing::decode_catalog(
        body,
        &scope(
            &["openai", "xai"],
            &["google", "google-vertex", "anthropic"],
        ),
    )
}

fn scope(direct: &[&str], references: &[&str]) -> PricingSourceScope {
    let mut sources: std::collections::BTreeMap<_, _> = direct
        .iter()
        .map(|vendor| {
            (
                vendor.to_string(),
                PricingCatalogSource::Direct(Default::default()),
            )
        })
        .collect();
    sources.insert(
        "mapped-provider".into(),
        PricingCatalogSource::References(
            references
                .iter()
                .map(|vendor| {
                    (
                        vendor.to_string(),
                        PricingSourceModel {
                            provider: vendor.to_string(),
                            model: "example".into(),
                            policy: Default::default(),
                        },
                    )
                })
                .collect(),
        ),
    );
    PricingSourceScope { catalogs: sources }
}

#[test]
fn source_selects_supported_providers_and_preserves_free_prices() {
    let catalog = json!({
        "openai":{"models":{
            "free":{"modalities":{"output":["text"]},"cost":{"input":0,"output":0}},
            "normal":{"modalities":{"output":["text"]},"cost":{"input":2.5,"output":10,"cache_read":0.25}},
            "image":{"modalities":{"output":["image"]},"cost":{"input":1,"output":2}},
            "invalid":{"modalities":{"output":["text"]},"cost":{"input":-1,"output":2}},
            "default-tier":{"modalities":{"output":["text"]},"cost":{"input":1,"output":2,"tiers":[{"tier":{"size":272000},"input":2,"output":4}]}},
            "wrong-tier":{"modalities":{"output":["text"]},"cost":{"input":1,"output":2,"tiers":[{"tier":{"type":"request","size":272000},"input":2,"output":4}]}}
        }},
        "xai":{"models":{}},
        "unrelated":{"models":{"secret":{}}}
    });
    let result = decode_catalog(&serde_json::to_vec(&catalog).unwrap()).unwrap();
    let models = &result["openai"];
    assert_eq!(models.values().flatten().count(), 3);
    assert_eq!(
        models["free"]
            .as_ref()
            .unwrap()
            .standard
            .input
            .ticks_per_token(),
        0
    );
    assert_eq!(
        models["normal"]
            .as_ref()
            .unwrap()
            .standard
            .cache_read
            .ticks_per_token(),
        2500
    );
    for skipped in ["image", "invalid", "wrong-tier"] {
        assert!(models[skipped].is_none(), "{skipped}");
    }
    assert!(!result.contains_key("unrelated"));
}

#[test]
fn source_rejects_empty_partial_or_malformed_documents() {
    for document in [
        json!({}),
        json!({"openai":{"models":{}}}),
        json!({"openai":{"models":{}},"xai":{"models":{}}}),
    ] {
        assert!(decode_catalog(&serde_json::to_vec(&document).unwrap()).is_err());
    }
    assert!(decode_catalog(b"not json").is_err());
}

#[test]
fn source_distinguishes_equal_audio_input_prices_from_separate_rates() {
    for (audio, long_audio, distinct) in [
        (json!(8), None, false),
        (json!(8.0), Some(json!(16)), false),
        (json!(9), None, true),
        (json!(8), Some(json!(17)), true),
        (json!(8), Some(json!(null)), true),
        (json!("invalid"), None, true),
    ] {
        let mut cost = json!({
            "input":8,"output":40,"cache_read":0.4,"cache_write":10,
            "input_audio":audio,
            "tiers":[{"tier":{"type":"context","size":272000},
                "input":16,"output":60,"cache_read":0.8,"cache_write":20}]
        });
        if let Some(audio) = long_audio {
            cost["tiers"][0]["input_audio"] = audio;
        }
        let source = json!({"xai":{"models":{}},"openai":{"models":{
            "gpt-6.3-astra":{"modalities":{"output":["text"]},"cost":cost}
        }}});
        let result = decode_catalog(&serde_json::to_vec(&source).unwrap()).unwrap();
        let model = result["openai"]["gpt-6.3-astra"].as_ref().unwrap();
        assert_eq!(model.has_distinct_audio_input_price, distinct, "{source}");
        assert_eq!(model.standard.input.ticks_per_token(), 80_000);
        assert_eq!(model.standard.output.ticks_per_token(), 400_000);
        let (threshold, long) = model.long_context.as_ref().unwrap();
        assert_eq!(*threshold, 272_000);
        assert_eq!(long.input.ticks_per_token(), 160_000);
        assert_eq!(long.output.ticks_per_token(), 600_000);
    }
}

#[test]
fn source_exposes_google_anthropic_and_vertex_reference_prices_with_supported_context_tiers() {
    let source = json!({
        "openai":{"models":{}}, "xai":{"models":{}},
        "google":{"models":{
            "flash":{"modalities":{"output":["text"]},"cost":{"input":0.3,"output":2.5,"input_audio":1}},
            "pro":{"modalities":{"output":["text"]},"cost":{"input":1.25,"output":10,"tiers":[{"tier":{"type":"context","size":200000},"input":2.5,"output":15}]}},
            "image":{"modalities":{"output":["text","image"]},"cost":{"input":0.5,"output":3}}
        }},
        "anthropic":{"models":{"sonnet":{"modalities":{"output":["text"]},"cost":{"input":2,"output":10,"cache_write":2.5,"cache_read":0.1}}}},
        "google-vertex":{"models":{"openai/gpt-oss-120b-maas":{"modalities":{"output":["text"]},"cost":{"input":0.09,"output":0.36}}}}
    });
    let result = decode_catalog(&serde_json::to_vec(&source).unwrap()).unwrap();
    let flash = result["google"]["flash"].as_ref().unwrap();
    assert_eq!(flash.standard.input.ticks_per_token(), 3000);
    assert!(flash.has_distinct_audio_input_price);
    let pro = result["google"]["pro"].as_ref().unwrap();
    let (threshold, rates) = pro.long_context.as_ref().unwrap();
    assert_eq!(*threshold, 200_000);
    assert_eq!(rates.output.ticks_per_token(), 150000);
    let sonnet = result["anthropic"]["sonnet"].as_ref().unwrap();
    assert_eq!(sonnet.standard.cache_write.ticks_per_token(), 25000);
    let oss = result["google-vertex"]["openai/gpt-oss-120b-maas"]
        .as_ref()
        .unwrap();
    assert_eq!(oss.standard.output.ticks_per_token(), 3600);
    assert!(result["google"]["image"].is_none());
}

#[test]
fn source_reads_the_registered_scope_without_a_host_allowlist() {
    let price = json!({"modalities":{"output":["text"]},"cost":{"input":1,"output":2}});
    let source = serde_json::to_vec(
        &json!({"custom-vendor":{"models":{"v1":price}}, "other":{"models":{"v1":price}}}),
    )
    .unwrap();
    let scope = scope(&["custom-vendor"], &["missing-reference"]);
    let preview = pricing::decode_catalog(&source, &scope).unwrap();
    assert_eq!(preview.keys().collect::<Vec<_>>(), ["custom-vendor"]);
}
