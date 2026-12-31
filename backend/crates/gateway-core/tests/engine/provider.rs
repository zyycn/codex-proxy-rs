//! 验证 Provider 注册唯一性与模型能力目录查询

use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::{StreamExt, stream};
use futures_timer::Delay;

use gateway_core::account::{AccountFeedbackStats, ProviderAccountId};
use gateway_core::engine::AttemptContext;
use gateway_core::engine::provider::{
    EventStream, Provider, ProviderCallMetadata, ProviderRegistry, ProviderRequest, ProviderStream,
    RegistryError,
};
use gateway_core::error::{ProviderError, ProviderErrorKind};
use gateway_core::event::{
    ContentItem, ContentKind, GatewayEvent, ProtocolWireEvent, ProviderEvent, ResponseMeta,
    TextDelta,
};
use gateway_core::operation::OperationKind;
use gateway_core::routing::{
    ModelCapabilities, ProviderCatalogGeneration, ProviderCatalogPort, ProviderCatalogUnavailable,
    ProviderKind, ProviderModelCapabilities, UpstreamModelId,
};
use gateway_core::upstream::{UpstreamSendState, UpstreamTransport};
use serde_json::json;

struct NamedProvider(&'static str);

#[async_trait]
impl Provider for NamedProvider {
    fn name(&self) -> &'static str {
        self.0
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(vec![ProviderModelCapabilities::new(
            UpstreamModelId::new("live-model").expect("model"),
            ModelCapabilities::new(BTreeSet::from([OperationKind::Generate]), None),
        )])
    }

    async fn execute(
        self: Arc<Self>,
        _request: ProviderRequest,
        _context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        Err(ProviderError::new(
            ProviderErrorKind::Unavailable,
            UpstreamSendState::NotSent,
        ))
    }
}

#[test]
fn registry_should_reject_duplicate_provider_name() {
    let mut builder = ProviderRegistry::builder();
    builder
        .register(Arc::new(NamedProvider("openai")))
        .expect("first provider is valid");

    let error = builder
        .register(Arc::new(NamedProvider("openai")))
        .expect_err("duplicate provider must fail");

    assert_eq!(
        error,
        RegistryError::Duplicate {
            provider: "openai".to_owned()
        }
    );
}

#[test]
fn registry_should_query_provider_compiled_model_capabilities() {
    let mut builder = ProviderRegistry::builder();
    builder
        .register(Arc::new(NamedProvider("openai")))
        .expect("provider");
    let registry = builder.build();
    let provider = ProviderKind::new("openai").expect("provider kind");
    let catalog: &dyn ProviderCatalogPort = &registry;
    let models = futures::executor::block_on(catalog.query_model_capabilities(&provider))
        .expect("live catalog");

    assert_eq!(
        catalog.catalog_generations(),
        std::collections::BTreeMap::from([(provider, ProviderCatalogGeneration::default())]),
    );
    assert_eq!(models[0].upstream_model().as_str(), "live-model");
    assert!(
        models[0]
            .capabilities()
            .match_requirements(&gateway_core::operation::CapabilityRequirements::new(
                OperationKind::Generate,
            ))
            .is_some()
    );
}

struct CatalogProvider(Result<Vec<ProviderModelCapabilities>, ProviderErrorKind>);

#[async_trait]
impl Provider for CatalogProvider {
    fn name(&self) -> &'static str {
        "alpha"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::new(7)
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        self.0
            .clone()
            .map_err(|kind| ProviderError::new(kind, UpstreamSendState::NotSent))
    }

    async fn execute(
        self: Arc<Self>,
        _: ProviderRequest,
        _: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        panic!("目录端口不得触发执行")
    }
}

#[test]
fn registry_catalog_port_should_preserve_unknown_and_known_empty_catalogs() {
    let provider = ProviderKind::new("alpha").expect("provider");
    for (response, expected) in [
        (
            Err(ProviderErrorKind::Unavailable),
            Err(ProviderCatalogUnavailable),
        ),
        (Ok(Vec::new()), Ok(Vec::new())),
    ] {
        let registry =
            ProviderRegistry::new([Arc::new(CatalogProvider(response)) as Arc<dyn Provider>])
                .expect("registry");
        let catalog: &dyn ProviderCatalogPort = &registry;

        assert_eq!(
            futures::executor::block_on(catalog.query_model_capabilities(&provider)),
            expected,
        );
        assert_eq!(
            catalog.catalog_generations().get(&provider),
            Some(&ProviderCatalogGeneration::new(7)),
            "目录不可读也不能丢失注册身份和最近成功发布的代次",
        );
    }
}

#[test]
fn registry_catalog_port_should_report_unregistered_provider_as_unknown() {
    let registry = ProviderRegistry::default();
    let catalog: &dyn ProviderCatalogPort = &registry;
    let provider = ProviderKind::new("missing").expect("provider");

    assert_eq!(
        futures::executor::block_on(catalog.query_model_capabilities(&provider)),
        Err(ProviderCatalogUnavailable),
    );
    assert!(catalog.catalog_generations().is_empty());
}

struct DropLease(Arc<AtomicBool>);

impl Drop for DropLease {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn provider_stream_should_release_owned_lease_on_drop() {
    let released = Arc::new(AtomicBool::new(false));
    let metadata = ProviderCallMetadata::new(
        ProviderKind::new("openai").expect("valid provider"),
        UpstreamModelId::new("gpt-5").expect("valid model"),
        ProviderAccountId::new("acct_drop").expect("account"),
        UpstreamTransport::new("http_sse").expect("valid transport"),
    );
    let events: EventStream = Box::pin(stream::empty());
    let provider_stream = ProviderStream::new(metadata, events, DropLease(Arc::clone(&released)));

    drop(provider_stream);

    assert!(released.load(Ordering::SeqCst));
}

#[test]
fn accountless_stream_keeps_endpoint_headers_and_skips_account_feedback() {
    use bytes::Bytes;
    use gateway_core::event::{ProviderResponseHeader, ProviderResponseObservation};
    use std::time::{Instant, SystemTime};

    for model in [None, Some(UpstreamModelId::new("render").unwrap())] {
        let feedback = Arc::new(AccountFeedbackStats::default());
        let transport = UpstreamTransport::new("http").unwrap();
        let metadata = ProviderCallMetadata::without_account(
            ProviderKind::new("p-example").unwrap(),
            model.clone(),
            transport.clone(),
        );
        assert_eq!(metadata.account_id(), None);
        assert_eq!(metadata.upstream_model(), model.as_ref());
        let headers = vec![
            ProviderResponseHeader::new("x-endpoint", Bytes::from_static(b"first")),
            ProviderResponseHeader::new("x-endpoint", Bytes::from_static(b"second")),
        ];
        let mut event = ProviderEvent::wire(
            ProtocolWireEvent::raw_http_body("provider-http", Bytes::new()).unwrap(),
        )
        .with_endpoint_head(202, headers.clone());
        event.attach_observation(ProviderResponseObservation::new(transport));
        let mut stream = ProviderStream::new(metadata, stream::iter([Ok(event)]), ())
            .with_account_feedback(feedback.clone());
        let mut event = futures::executor::block_on(stream.next()).unwrap().unwrap();
        assert!(event.take_observation().is_some());
        assert_eq!(event.endpoint_head(), Some((202, headers.as_slice())));
        event.replace_wire(None);
        assert!(event.has_client_event());
        assert!(futures::executor::block_on(stream.next()).is_none());
        assert!(
            feedback
                .snapshot_recent_requests_at(Instant::now(), SystemTime::now())
                .windows
                .is_empty()
        );
    }
}

#[test]
fn provider_stream_should_report_common_account_success_and_first_output() {
    let feedback = Arc::new(AccountFeedbackStats::default());
    let provider = ProviderKind::new("openai").expect("valid provider");
    let account = ProviderAccountId::new("acct_stream_success").expect("account");
    let metadata = ProviderCallMetadata::new(
        provider.clone(),
        UpstreamModelId::new("gpt-5").expect("valid model"),
        account.clone(),
        UpstreamTransport::new("http_sse").expect("valid transport"),
    );
    let response = ResponseMeta::new("resp_upstream", "gpt-5");
    let events: EventStream = Box::pin(
        stream::iter([
            Ok(GatewayEvent::Started(response.clone()).into()),
            Ok(GatewayEvent::ContentAdded(ContentItem::new(0, ContentKind::Text)).into()),
            Ok(GatewayEvent::TextDelta(TextDelta {
                content_index: 0,
                text: "hello".to_owned(),
            })
            .into()),
            Ok(GatewayEvent::Completed(response).into()),
        ])
        .then(|event| async move {
            Delay::new(std::time::Duration::from_millis(2)).await;
            event
        }),
    );
    let mut provider_stream =
        ProviderStream::new(metadata, events, ()).with_account_feedback(Arc::clone(&feedback));

    futures::executor::block_on(async {
        while let Some(event) = provider_stream.next().await {
            event.expect("valid provider event");
        }
    });

    let (failure_rate, first_output_ms) = feedback.scheduling_signals(&provider, &account);
    assert_eq!(failure_rate, Some(0));
    assert!(first_output_ms.is_some_and(|value| value >= 2));
    assert_eq!(
        feedback.recent_requests(&provider, &account, Some("gpt-5")),
        1
    );
}

#[test]
fn provider_stream_should_not_sequence_gate_canonical_observation_attached_to_wire() {
    let metadata = ProviderCallMetadata::new(
        ProviderKind::new("openai").expect("valid provider"),
        UpstreamModelId::new("gpt-5").expect("valid model"),
        ProviderAccountId::new("acct_wire").expect("account"),
        UpstreamTransport::new("http_sse").expect("valid transport"),
    );
    let wire = ProtocolWireEvent::json(
        "openai",
        Some("response.output_text.delta".to_owned()),
        json!({"type":"response.output_text.delta","delta":"hello"}),
    )
    .expect("wire event");
    let events: EventStream = Box::pin(stream::iter([Ok(ProviderEvent::canonical_with_wire(
        vec![GatewayEvent::TextDelta(TextDelta {
            content_index: 0,
            text: "hello".to_owned(),
        })],
        wire,
    ))]));
    let mut provider_stream = ProviderStream::new(metadata, events, ());

    let delivered = futures::executor::block_on(provider_stream.next())
        .expect("wire-backed event")
        .expect("wire-backed observation must be deliverable");

    assert!(matches!(
        delivered.canonical_facts(),
        [GatewayEvent::TextDelta(delta)] if delta.text == "hello"
    ));
    assert!(futures::executor::block_on(provider_stream.next()).is_none());
}

#[test]
fn provider_stream_should_validate_complete_facts_across_mixed_wire_events() {
    for wire_started in [false, true] {
        let metadata = ProviderCallMetadata::new(
            ProviderKind::new("openai").unwrap(),
            UpstreamModelId::new("gpt-5").unwrap(),
            ProviderAccountId::new("acct_mixed").unwrap(),
            UpstreamTransport::new("http_json").unwrap(),
        );
        let response = ResponseMeta::new("response-mixed", "gpt-5");
        let wire = || ProtocolWireEvent::json("openai", None, json!({})).unwrap();
        let started = GatewayEvent::Started(response.clone());
        let started = if wire_started {
            ProviderEvent::canonical_with_wire(vec![started], wire())
        } else {
            ProviderEvent::canonical(started)
        };
        let events = vec![
            Ok(started),
            Ok(ProviderEvent::canonical(GatewayEvent::Usage(
                gateway_core::metering::Usage {
                    input_tokens: Some(7),
                    ..Default::default()
                },
            ))),
            Ok(ProviderEvent::canonical_with_wire(
                vec![GatewayEvent::Completed(response)],
                wire(),
            )),
        ];
        let mut provider = ProviderStream::new(metadata, Box::pin(stream::iter(events)), ());
        futures::executor::block_on(async {
            for _ in 0..3 {
                assert!(provider.next().await.unwrap().is_ok());
            }
            assert!(provider.next().await.is_none());
        });
    }
}

#[test]
fn provider_stream_should_reject_invalid_wire_facts_when_canonical_output_is_used() {
    for invalid_wire_first in [false, true] {
        let metadata = ProviderCallMetadata::new(
            ProviderKind::new("openai").unwrap(),
            UpstreamModelId::new("gpt-5").unwrap(),
            ProviderAccountId::new("acct_mixed").unwrap(),
            UpstreamTransport::new("http_json").unwrap(),
        );
        let started = GatewayEvent::Started(ResponseMeta::new("response-mixed", "gpt-5"));
        let canonical = ProviderEvent::canonical(started.clone());
        let wire = ProviderEvent::canonical_with_wire(
            vec![if invalid_wire_first {
                GatewayEvent::Usage(Default::default())
            } else {
                started
            }],
            ProtocolWireEvent::json("openai", None, json!({})).unwrap(),
        );
        let events = if invalid_wire_first {
            vec![Ok(wire), Ok(canonical)]
        } else {
            vec![Ok(canonical), Ok(wire)]
        };
        let mut provider = ProviderStream::new(metadata, Box::pin(stream::iter(events)), ());
        futures::executor::block_on(async {
            assert!(provider.next().await.unwrap().is_ok());
            let error = provider.next().await.unwrap().unwrap_err();
            assert_eq!(error.kind(), ProviderErrorKind::Protocol);
            assert!(provider.next().await.is_none());
        });
    }
}

#[test]
fn provider_stream_should_report_confirmed_sent_failure_but_ignore_unconfirmed_failure() {
    let feedback = Arc::new(AccountFeedbackStats::default());
    let provider = ProviderKind::new("xai").expect("valid provider");
    let sent_account = ProviderAccountId::new("acct_stream_sent").expect("account");
    let ambiguous_account = ProviderAccountId::new("acct_stream_ambiguous").expect("account");
    let not_sent_account = ProviderAccountId::new("acct_stream_not_sent").expect("account");
    for (account, send_state) in [
        (sent_account.clone(), UpstreamSendState::Sent),
        (ambiguous_account.clone(), UpstreamSendState::Ambiguous),
        (not_sent_account.clone(), UpstreamSendState::NotSent),
    ] {
        let metadata = ProviderCallMetadata::new(
            provider.clone(),
            UpstreamModelId::new("grok-4.5").expect("valid model"),
            account.clone(),
            UpstreamTransport::new("http_sse").expect("valid transport"),
        );
        let events: EventStream = Box::pin(stream::iter([
            Ok(gateway_core::event::ProviderEvent::observation(
                gateway_core::event::ProviderResponseObservation::new(
                    UpstreamTransport::new("http_sse").unwrap(),
                ),
            )),
            Err(ProviderError::new(ProviderErrorKind::Transport, send_state)),
        ]));
        let mut provider_stream =
            ProviderStream::new(metadata, events, ()).with_account_feedback(Arc::clone(&feedback));
        futures::executor::block_on(async {
            provider_stream.next().await.unwrap().unwrap();
            assert_eq!(
                feedback.recent_requests(&provider, &account, Some("grok-4.5")),
                0
            );
            assert!(
                provider_stream
                    .next()
                    .await
                    .is_some_and(|event| event.is_err())
            );
        });
    }

    for (account, count) in [
        (&sent_account, 1),
        (&ambiguous_account, 0),
        (&not_sent_account, 0),
    ] {
        assert_eq!(
            feedback.recent_requests(&provider, account, Some("grok-4.5")),
            count
        );
    }

    assert_eq!(
        feedback.scheduling_signals(&provider, &sent_account).0,
        Some(2_000)
    );
    assert_eq!(
        feedback.scheduling_signals(&provider, &ambiguous_account),
        (None, None)
    );
    assert_eq!(
        feedback.scheduling_signals(&provider, &not_sent_account),
        (None, None)
    );
}

#[test]
fn provider_stream_should_ignore_repeated_failures_rejected_by_the_filter() {
    let feedback = Arc::new(AccountFeedbackStats::default());
    let provider = ProviderKind::new("openai").expect("valid provider");
    let account = ProviderAccountId::new("acct_client_config_error").expect("account");

    for _ in 0..100 {
        let metadata = ProviderCallMetadata::new(
            provider.clone(),
            UpstreamModelId::new("gpt-5").expect("valid model"),
            account.clone(),
            UpstreamTransport::new("http_sse").expect("valid transport"),
        );
        let events: EventStream = Box::pin(stream::iter([Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            UpstreamSendState::Sent,
        ))]));
        let mut provider_stream = ProviderStream::new(metadata, events, ())
            .with_filtered_account_feedback(Arc::clone(&feedback), |_| false);

        futures::executor::block_on(async {
            assert!(
                provider_stream
                    .next()
                    .await
                    .is_some_and(|event| event.is_err())
            );
        });
    }

    assert_eq!(
        feedback.scheduling_signals(&provider, &account),
        (None, None)
    );
    assert_eq!(
        feedback.recent_requests(&provider, &account, Some("gpt-5")),
        100
    );
}

#[test]
fn provider_stream_should_score_only_the_final_same_account_failure() {
    let feedback = Arc::new(AccountFeedbackStats::default());
    let provider = ProviderKind::new("openai").expect("valid provider");
    let account = ProviderAccountId::new("acct_same_account_failure").expect("account");

    for retry_index in 1..=3 {
        let metadata = ProviderCallMetadata::new(
            provider.clone(),
            UpstreamModelId::new("gpt-5").expect("valid model"),
            account.clone(),
            UpstreamTransport::new("websocket").expect("valid transport"),
        );
        let error = ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Sent)
            .with_pre_delivery_transport_retry(
                NonZeroU32::new(retry_index).expect("positive retry index"),
                Duration::ZERO,
            );
        let events: EventStream = Box::pin(stream::iter([Err(error)]));
        let mut provider_stream = ProviderStream::new(metadata, events, ())
            .with_filtered_account_feedback(Arc::clone(&feedback), |_| true);

        futures::executor::block_on(async {
            assert!(
                provider_stream
                    .next()
                    .await
                    .is_some_and(|event| event.is_err())
            );
        });
    }

    let metadata = ProviderCallMetadata::new(
        provider.clone(),
        UpstreamModelId::new("gpt-5").expect("valid model"),
        account.clone(),
        UpstreamTransport::new("websocket").expect("valid transport"),
    );
    let events: EventStream = Box::pin(stream::iter([Err(ProviderError::new(
        ProviderErrorKind::Transport,
        UpstreamSendState::Sent,
    ))]));
    let mut provider_stream = ProviderStream::new(metadata, events, ())
        .with_filtered_account_feedback(Arc::clone(&feedback), |_| true);
    futures::executor::block_on(async {
        assert!(
            provider_stream
                .next()
                .await
                .is_some_and(|event| event.is_err())
        );
    });

    assert_eq!(
        feedback.scheduling_signals(&provider, &account).0,
        Some(2_000)
    );
}

#[test]
fn provider_stream_should_report_one_success_after_same_account_retry() {
    let feedback = Arc::new(AccountFeedbackStats::default());
    let provider = ProviderKind::new("openai").expect("valid provider");
    let account = ProviderAccountId::new("acct_same_account_success").expect("account");
    let retry_metadata = ProviderCallMetadata::new(
        provider.clone(),
        UpstreamModelId::new("gpt-5").expect("valid model"),
        account.clone(),
        UpstreamTransport::new("websocket").expect("valid transport"),
    );
    let retry_error = ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::Sent)
        .with_pre_delivery_transport_fallback();
    let retry_events: EventStream = Box::pin(stream::iter([Err(retry_error)]));
    let mut retry_stream = ProviderStream::new(retry_metadata, retry_events, ())
        .with_filtered_account_feedback(Arc::clone(&feedback), |_| true);
    futures::executor::block_on(async {
        assert!(
            retry_stream
                .next()
                .await
                .is_some_and(|event| event.is_err())
        );
    });

    let success_metadata = ProviderCallMetadata::new(
        provider.clone(),
        UpstreamModelId::new("gpt-5").expect("valid model"),
        account.clone(),
        UpstreamTransport::new("http_sse").expect("valid transport"),
    );
    let success_events: EventStream = Box::pin(stream::empty());
    let mut success_stream = ProviderStream::new(success_metadata, success_events, ())
        .with_filtered_account_feedback(Arc::clone(&feedback), |_| true);
    futures::executor::block_on(async {
        assert!(success_stream.next().await.is_none());
    });

    assert_eq!(feedback.scheduling_signals(&provider, &account).0, Some(0));
}
