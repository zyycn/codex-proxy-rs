//! ProtoJSON 零值、缺失模型额度与原生分组的完整观测链路

use crate::support::Fixture;
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn omitted_fractions_exhaust_returned_buckets_without_exhausting_missing_models() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    for (action, body) in [
        (
            "fetchLicenses",
            json!({"licenses":[{"userTier":"g1-pro-tier"}]}),
        ),
        (
            "fetchConfig",
            json!({"availableExperiences":[
                {"name":"neon-alias","model":{"modelId":"neon","modelProvider":"GOOGLE"}},
                {"name":"another-alias","model":{"modelId":"neon","modelProvider":1}},
                {"name":"hydrogen","model":{"modelId":"hydrogen","modelProvider":"ANTHROPIC"}},
                {"name":"missing","model":{"modelId":"missing"}}
            ]}),
        ),
    ] {
        Mock::given(path(format!("/v1alpha:{action}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    let f = Fixture::new(&server.uri());
    let account = f.store.primary().loaded.lock().unwrap().account.clone();
    for remaining in [None, Some(0.6)] {
        let mut body = json!({
            "buckets":[{"model":{"modelId":"neon"}}],
            "quotaSummary":{"groups":[
                {"displayName":"Gemini Models","buckets":[
                    {"bucketId":"gemini-5h","displayName":"5h","refreshWindowLabel":"5h","resetTime":"2099-01-01T00:00:00Z"}
                ]},
                {"displayName":"Claude and GPT models","buckets":[
                    {"bucketId":"3p-weekly","displayName":"Weekly","refreshWindowLabel":"weekly","remainingFraction":0.8}
                ]}
            ]}
        });
        if let Some(remaining) = remaining {
            body["buckets"][0]["remainingFraction"] = json!(remaining);
            body["quotaSummary"]["groups"][0]["buckets"][0]["remainingFraction"] = json!(remaining);
        }
        let _mock = Mock::given(path("/v1alpha:fetchQuotaStatus"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        f.quota.refresh(account.id()).await.unwrap();
        // read 与 scheduling 均重新解码已保存快照，覆盖持久化往返。
        let view = f.quota.read(account.id()).await.unwrap();
        assert_eq!(
            view.windows[0].used_percent,
            Some(if remaining.is_none() { 100.0 } else { 40.0 })
        );
        assert_eq!(view.windows[0].limit_reached, remaining.is_none());
        assert!(!view.limit_reached);
        for model in ["neon-alias", "another-alias", "hydrogen", "missing"] {
            let schedule = f
                .quota
                .scheduling(std::slice::from_ref(&account), model, None)
                .await
                .unwrap();
            assert_eq!(
                schedule[account.id()].exhausted,
                remaining.is_none() && model.ends_with("alias")
            );
        }
        let facts = f
            .quota
            .peer_model_facts(&[crate::support::account_record()])
            .await
            .unwrap();
        assert!(facts[account.id().as_str()].models["missing"].is_none());
    }
    let _mock = Mock::given(path("/v1alpha:fetchQuotaStatus"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"quotaSummary":{}})))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    f.quota.refresh(account.id()).await.unwrap();
    let empty = f.quota.read(account.id()).await.unwrap();
    assert!(empty.windows.is_empty());
    assert!(!empty.limit_reached);
}
