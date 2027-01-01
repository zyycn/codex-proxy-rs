//! 验证计费登记、上游尝试与已知费用的持久化顺序

use std::num::NonZeroU32;

use gateway_core::engine::budget::{ClientBudgetRegistration, ClientChargeJournal};

use super::*;

#[derive(Debug, Default)]
struct Journal {
    unavailable: bool,
    registered: Mutex<Option<ModelRequestId>>,
    attempts: Mutex<Vec<(NonZeroU32, Option<Decimal>)>>,
}

impl ClientChargeJournal for Journal {
    fn begin_attempt(&self, index: NonZeroU32) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        Box::pin(async move {
            assert!(self.registered.lock().unwrap().is_some());
            if self.unavailable {
                return Err(ClientBudgetError(None));
            }
            self.attempts.lock().unwrap().push((index, None));
            Ok(())
        })
    }

    fn record_amount(
        &self,
        index: NonZeroU32,
        amount: Decimal,
    ) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        Box::pin(async move {
            let mut attempts = self.attempts.lock().unwrap();
            let (started, cost) = attempts.last_mut().expect("must begin before recording");
            assert_eq!(*started, index);
            *cost = Some(amount);
            Ok(())
        })
    }

    fn verify_revision(&self) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        Box::pin(async { Ok(()) })
    }
}

struct SharedBudget {
    journal: Arc<Journal>,
    budget: Arc<Budget>,
}

pub(super) fn limited_budget(admissions: &Admissions) -> Arc<dyn ClientBudgetPort> {
    Arc::new(SharedBudget {
        journal: Arc::default(),
        budget: Arc::new(Budget {
            active: admissions.active.clone(),
            ..Default::default()
        }),
    })
}

impl ClientBudgetPort for SharedBudget {
    fn admit(
        &self,
        key: ClientApiKeyId,
        revision: ConfigRevision,
    ) -> BoxFuture<'_, Result<Option<ConfigRevision>, GatewayError>> {
        self.budget.admit(key, revision)
    }

    fn register(
        &self,
        key: ClientApiKeyId,
        id: ModelRequestId,
        revision: ConfigRevision,
    ) -> BoxFuture<'_, Result<ClientBudgetRegistration, GatewayError>> {
        Box::pin(async move {
            self.admit(key, revision).await?;
            assert_eq!(revision.get(), 1);
            assert!(
                self.journal
                    .registered
                    .lock()
                    .unwrap()
                    .replace(id)
                    .is_none()
            );
            Ok(ClientBudgetRegistration {
                journal: Some(self.journal.clone()),
                requires_pricing: true,
            })
        })
    }

    fn settle(&self, charge: ClientBudgetCharge) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        assert_eq!(
            self.journal.registered.lock().unwrap().as_ref(),
            Some(&charge.request_id)
        );
        self.budget.settle(charge)
    }
}

#[test]
fn requires_durable_attempt_before_provider_and_records_cost_before_completion() {
    block_on(async {
        for unavailable in [false, true] {
            let admissions = Arc::new(Admissions::default());
            let budget = Arc::new(Budget {
                active: admissions.active.clone(),
                ..Default::default()
            });
            let journal = Arc::new(Journal {
                unavailable,
                ..Default::default()
            });
            let service = charged_service(admissions.clone(), None, false).with_budget(Arc::new(
                SharedBudget {
                    journal: journal.clone(),
                    budget: budget.clone(),
                },
            ));
            let mut started = service
                .start(request(&service, ClientTransport::HttpSse))
                .await
                .unwrap();
            if unavailable {
                let result = started.session.next_event().await;
                assert!(matches!(result, Err(EngineError::Provider(error))
                    if error.kind() == ProviderErrorKind::ProviderInfrastructureUnavailable
                        && error.send_state() == UpstreamSendState::NotSent));
                assert!(journal.attempts.lock().unwrap().is_empty());
                assert_eq!(budget.charges.lock().unwrap()[0].amount_usd, Decimal::ZERO);
                assert!(!admissions.active.load(Ordering::SeqCst));
            } else {
                consume_charged_prefix(started.session.as_mut()).await;
                assert_eq!(
                    *journal.attempts.lock().unwrap(),
                    [(NonZeroU32::MIN, Some(known_charge()))]
                );
                assert_eq!(budget.settlements.load(Ordering::SeqCst), 0);
                started.session.detach_finalize().await;
                assert_cleanup_completed(&admissions, &budget, &started.request_id);
            }
        }
    });
}
