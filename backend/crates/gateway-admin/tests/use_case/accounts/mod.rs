//! 账号管理用例测试及共享 Provider、存储替身

mod reset_credit_automation;

use gateway_core::engine::probe::AccountProbeTarget;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use futures::{StreamExt as _, future::BoxFuture};
use gateway_core::{
    account::{CredentialState, OpaqueProviderData, ProviderAccountId, QuotaEvidence, QuotaState},
    engine::probe::{
        AccountProbe, AccountProbeError, AccountProbeErrorSource, AccountProbeRequest,
        AccountProbeResult,
    },
    error::{ClientVisibleUpstreamError, GatewayError, GatewayErrorKind},
    operation::{GenerateRequest, Operation, ProtocolPayload},
    routing::ProviderKind,
    upstream::UpstreamSendState,
};

use gateway_admin::{
    AdminServices,
    model::{
        AdminError, MutationContext, Revision,
        accounts::{
            AccountConnectionTestEvent, AccountListQuery, AccountPage, AccountPageItem,
            AccountRecord, AccountRuntimeSnapshot, AccountSummary, AccountUpdateResult,
            AccountUsage, AccountUsageWindowQuery, AccountUsageWindowResult, AccountsUpdateResult,
            BatchUpdateAccounts, DeleteAccounts, UpdateAccount,
        },
        observability::TimeRange,
        provider_credentials::{
            AccountUsagePeriod, AuthorizationCommit, AuthorizationCommitGuard,
            AuthorizationCredentialCommit, AuthorizationMutationTarget, AuthorizationStarted,
            BuiltinAccountIdentity, CompleteAuthorization, ConsumeProviderResetCredit,
            CredentialChange, CredentialCommitGuard, CredentialDetails, CredentialImportCommit,
            CredentialImportResult, CredentialMutationResult, CredentialRotationCommit,
            PendingAuthorizationMutation, PrepareCredentialImport, PrepareCredentialRefresh,
            PrepareCredentialRotation, PreparedAuthorizationCommit,
            PreparedAuthorizationCredential, PreparedCredentialCreate, PreparedCredentialImport,
            PreparedCredentialRotation, PreparedCredentialRotationFacts, PreparedPluginAccountSave,
            ProviderDocument, ProviderExport, ProviderExportCredentialInput, ProviderModels,
            ProviderProfileActivityInsights, ProviderProfileStatistics,
            ProviderProfileStatisticsSummary, ProviderQuota, ProviderQuotaReadRequest,
            ProviderQuotaRequest, ProviderQuotaWindow, ProviderResetCreditResult,
            ProviderSubscription, QuotaLocalUsageAttribution,
        },
        quota_forecast::{QuotaForecastHistory, QuotaForecastUsage},
        settings::{
            AdminApiKey, AdminApiKeyMutation, ReplaceRuntimeSettings, RotationStrategy,
            RuntimeSettings,
        },
    },
    ports::{
        provider::{
            ProviderAdmin, ProviderAdminError, ProviderAdminErrorKind, ProviderAdminRegistry,
        },
        reset_credit_automation::ResetCreditGuard,
        store::{
            AccountRuntimeStore, AccountStore, AdminStoreError, AdminStoreErrorKind,
            AdminStoreResult, SettingsStore,
        },
    },
};
use serde_json::{Map, json};

pub(super) type EventLog = Arc<Mutex<Vec<&'static str>>>;

pub(super) struct FakeProviderAdmin {
    kind: ProviderKind,
    usage_lookback: Mutex<gateway_admin::model::provider_credentials::AccountUsageLookback>,
    capabilities: Mutex<gateway_admin::model::accounts::ProviderAccountCapabilities>,
    events: EventLog,
    failure: Mutex<Option<ProviderAdminError>>,
    import_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    quota_failure: Mutex<Option<ProviderAdminErrorKind>>,
    pending: Arc<Mutex<Option<PendingAuthorizationMutation>>>,
    retry_authorization_after_abort: Mutex<bool>,
    export_inputs: Mutex<Vec<ProviderExportCredentialInput>>,
    import_accounts: Mutex<Vec<(&'static str, &'static str)>>,
    quota_requests: Mutex<Vec<ProviderQuotaRequest>>,
    quota_started: tokio::sync::Notify,
    quota_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    quota: Mutex<ProviderQuota>,
    quota_refresh_account: Mutex<Option<(Arc<FakeAccountStore>, AccountRecord)>>,
    current_credential_revision: Mutex<Revision>,
    reset_credit_commands: Mutex<Vec<ConsumeProviderResetCredit>>,
    reset_credits: Mutex<Vec<gateway_admin::model::provider_credentials::ProviderResetCredit>>,
    reset_credit_failure: Mutex<Option<ProviderAdminErrorKind>>,
    reset_credit_result: Mutex<String>,
    reset_credit_query_started: tokio::sync::Notify,
    reset_credit_query_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    reset_credit_consume_started: tokio::sync::Notify,
    reset_credit_consume_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    profile_result: Mutex<Result<ProviderProfileStatistics, ProviderAdminError>>,
    subscription_result: Mutex<Result<Option<ProviderSubscription>, ProviderAdminErrorKind>>,
    personal_info_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
}

impl FakeProviderAdmin {
    pub(super) fn new(kind: &str, events: EventLog) -> Arc<Self> {
        Arc::new(Self {
            kind: ProviderKind::new(kind).expect("provider kind"),
            usage_lookback: Mutex::default(),
            capabilities: Mutex::new(
                gateway_admin::model::accounts::ProviderAccountCapabilities {
                    quota_refresh: true,
                    quota_forecast: true,
                    ..Default::default()
                },
            ),
            events,
            failure: Mutex::new(None),
            import_gate: Mutex::new(None),
            quota_failure: Mutex::new(None),
            pending: Arc::new(Mutex::new(None)),
            retry_authorization_after_abort: Mutex::new(false),
            export_inputs: Mutex::new(Vec::new()),
            import_accounts: Mutex::new(vec![("acct_prepared", "oauth")]),
            quota_requests: Mutex::new(Vec::new()),
            quota_started: tokio::sync::Notify::new(),
            quota_gate: Mutex::new(None),
            quota: Mutex::new(empty_quota()),
            quota_refresh_account: Mutex::new(None),
            current_credential_revision: Mutex::new(revision(1)),
            reset_credit_commands: Mutex::new(Vec::new()),
            reset_credits: Mutex::default(),
            reset_credit_failure: Mutex::default(),
            reset_credit_result: Mutex::new("reset".into()),
            reset_credit_query_started: tokio::sync::Notify::new(),
            reset_credit_query_gate: Mutex::new(None),
            reset_credit_consume_started: tokio::sync::Notify::new(),
            reset_credit_consume_gate: Mutex::new(None),
            profile_result: Mutex::new(Ok(empty_profile_statistics())),
            subscription_result: Mutex::new(Ok(None)),
            personal_info_barrier: Mutex::new(None),
        })
    }

    pub(super) fn block_imports(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.import_gate.lock().expect("import gate") = Some(gate.clone());
        gate
    }

    pub(super) fn fail_next(&self, kind: ProviderAdminErrorKind) {
        *self.failure.lock().expect("provider failure") = Some(ProviderAdminError::new(kind));
    }

    async fn wait_personal_info_queries(&self) {
        let barrier = self.personal_info_barrier.lock().unwrap().clone();
        if let Some(barrier) = barrier {
            barrier.wait().await;
            barrier.wait().await;
        }
    }

    fn fail_next_with_message(&self, kind: ProviderAdminErrorKind, message: &str) {
        *self.failure.lock().expect("provider failure") =
            Some(ProviderAdminError::new(kind).with_message(message));
    }

    pub(super) fn fail_next_with_problem(
        &self,
        problem: gateway_admin::model::problem::ProviderError,
    ) {
        *self.failure.lock().expect("provider failure") = Some(
            ProviderAdminError::from(problem)
                .with_message("upstream body containing a secret token"),
        );
    }

    pub(super) fn fail_next_quota(&self, kind: ProviderAdminErrorKind) {
        *self.quota_failure.lock().expect("provider quota failure") = Some(kind);
    }

    pub(super) fn set_import_accounts(&self, accounts: &[(&'static str, &'static str)]) {
        *self
            .import_accounts
            .lock()
            .expect("provider import accounts") = accounts.to_vec();
    }

    pub(super) fn quota_requests(&self) -> Vec<ProviderQuotaRequest> {
        self.quota_requests
            .lock()
            .expect("provider quota requests")
            .clone()
    }

    pub(super) fn pause_next_quota(&self) -> tokio::sync::oneshot::Sender<()> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        *self.quota_gate.lock().expect("quota gate") = Some(receiver);
        sender
    }

    pub(super) async fn wait_for_quota_requests(&self, expected: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let notified = self.quota_started.notified();
                if self.quota_requests().len() >= expected {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("quota observation started");
    }

    fn reset_credit_commands(&self) -> Vec<ConsumeProviderResetCredit> {
        self.reset_credit_commands
            .lock()
            .expect("provider reset-credit commands")
            .clone()
    }

    pub(super) fn set_quota(&self, quota: ProviderQuota) {
        *self.quota.lock().expect("provider quota") = quota;
    }

    fn quota_result(&self) -> Result<ProviderQuota, ProviderAdminError> {
        if let Some(kind) = self
            .quota_failure
            .lock()
            .expect("provider quota failure")
            .take()
        {
            return Err(ProviderAdminError::new(kind));
        }
        Ok(self.quota.lock().expect("provider quota").clone())
    }

    pub(super) fn pending(&self) -> Option<PendingAuthorizationMutation> {
        self.pending.lock().expect("pending authorization").clone()
    }

    pub(super) fn retry_authorization_after_abort(&self) {
        *self
            .retry_authorization_after_abort
            .lock()
            .expect("authorization retry") = true;
    }

    pub(super) fn set_current_credential_revision(&self, revision: Revision) {
        *self
            .current_credential_revision
            .lock()
            .expect("current credential revision") = revision;
    }

    fn export_inputs(&self) -> Vec<ProviderExportCredentialInput> {
        self.export_inputs.lock().expect("export inputs").clone()
    }

    fn record(&self, event: &'static str) {
        self.events.lock().expect("provider events").push(event);
    }

    fn require_available(&self) -> Result<(), ProviderAdminError> {
        match self.failure.lock().expect("provider failure").take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn prepared_rotation(&self, account: &AccountRecord) -> PreparedCredentialRotation {
        PreparedCredentialRotation::new(
            PreparedCredentialRotationFacts {
                account_id: ProviderAccountId::new(account.id.clone()).expect("account ID"),
                provider_kind: account.provider_kind.clone(),
                expected_credential_revision: *self
                    .current_credential_revision
                    .lock()
                    .expect("current credential revision"),
                replacement_identity: None,
                name: account.name.clone(),
                email: account.email.clone(),
                plan_type: account.plan_type.clone(),
                preserve_profile: false,
                preserve_catalog_etag: None,
                preserve_credential_state: false,
                preserve_access_token_expiry: false,
                provider_material: document(),
                has_refresh_token: account.has_refresh_token,
                access_token_expires_at: account
                    .access_token_expires_at
                    .map(|expires_at| expires_at + TimeDelta::hours(1)),
                next_refresh_at: account.next_refresh_at,
            },
            Box::new(RecordingGuard::new(self.events.clone())),
        )
    }
}

#[async_trait]
impl ProviderAdmin for FakeProviderAdmin {
    fn needs_rolling_usage_for_quota(&self, authentication_kind: &str) -> bool {
        self.kind.as_str() == "xai" && authentication_kind == "oauth"
    }

    fn account_usage_lookback(
        &self,
    ) -> gateway_admin::model::provider_credentials::AccountUsageLookback {
        *self.usage_lookback.lock().unwrap()
    }

    fn peer_authentication_kinds(&self) -> &[&str] {
        match self.kind.as_str() {
            "openai" => &["api_key"],
            _ => &[],
        }
    }

    fn account_capabilities(
        &self,
        _account_id: &ProviderAccountId,
        authentication_kind: &str,
    ) -> gateway_admin::model::accounts::ProviderAccountCapabilities {
        let mut capabilities = *self.capabilities.lock().unwrap();
        capabilities.quota_refresh &= authentication_kind == "oauth";
        capabilities.quota_forecast &= authentication_kind == "oauth";
        capabilities
    }
    fn provider_kind(&self) -> &ProviderKind {
        &self.kind
    }

    async fn profile_statistics(
        &self,
        _: &ProviderAccountId,
    ) -> Result<ProviderProfileStatistics, ProviderAdminError> {
        self.record("provider.profile_statistics");
        self.wait_personal_info_queries().await;
        self.profile_result.lock().unwrap().clone()
    }

    async fn subscription(
        &self,
        _: &AccountRecord,
        _: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<Option<ProviderSubscription>, ProviderAdminError> {
        self.record("provider.subscription");
        self.wait_personal_info_queries().await;
        self.subscription_result
            .lock()
            .unwrap()
            .clone()
            .map_err(ProviderAdminError::new)
    }

    fn plan_type_display(&self, plan_type: &str) -> Option<String> {
        if self.kind.as_str() == "antigravity" {
            return None;
        }
        Some(match plan_type {
            "prolite" => "ProLite".to_owned(),
            "pro" => "Pro".to_owned(),
            "promax" => "ProMax".to_owned(),
            _ => format!("{} display: {plan_type}", self.kind),
        })
    }

    async fn account_unavailable(&self, _: &ProviderAccountId) {
        self.record("provider.account_unavailable");
    }

    async fn account_facts_changed(
        &self,
        _: gateway_admin::ports::provider::AccountFactsChange<'_>,
    ) {
        self.record("provider.account_facts_changed");
    }

    async fn connection_test_operation(
        &self,
        model: &gateway_core::routing::UpstreamModelId,
        input: &str,
    ) -> Result<gateway_core::operation::Operation, ProviderAdminError> {
        let payload = ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!(model.as_str())),
                ("input".to_owned(), json!(input)),
                ("stream".to_owned(), json!(true)),
                ("store".to_owned(), json!(false)),
            ]),
        )
        .map_err(|_| ProviderAdminError::new(ProviderAdminErrorKind::Invalid))?;
        Ok(Operation::Generate(GenerateRequest::from_protocol_payload(
            payload,
        )))
    }

    fn dashboard_wire_profile(
        &self,
    ) -> Option<gateway_admin::model::observability::DashboardWireProfile> {
        None
    }

    fn calculated_billing(
        &self,
        _: &gateway_admin::model::observability::ProviderBillingInput,
    ) -> Result<
        Option<gateway_admin::model::observability::CalculatedBillingBreakdown>,
        ProviderAdminError,
    > {
        Ok(None)
    }

    async fn prepare_import(
        &self,
        _command: PrepareCredentialImport,
    ) -> Result<PreparedCredentialImport, ProviderAdminError> {
        self.record("provider.prepare_import");
        let gate = self.import_gate.lock().expect("import gate").clone();
        if let Some(gate) = gate {
            gate.acquire().await.expect("import permit").forget();
        }
        self.require_available()?;
        let accounts = self
            .import_accounts
            .lock()
            .expect("provider import accounts")
            .clone();
        Ok(PreparedCredentialImport {
            provider_kind: self.kind.clone(),
            credentials: accounts
                .into_iter()
                .map(|(account_id, authentication_kind)| {
                    let mut credential =
                        prepared_create_with_id(self.kind.clone(), account_id, "prepared-import");
                    credential.authentication_kind = authentication_kind.into();
                    credential
                })
                .collect(),
        })
    }

    async fn start_authorization(
        &self,
        pending: gateway_admin::model::provider_credentials::PendingAuthorizationMutation,
    ) -> Result<AuthorizationStarted, ProviderAdminError> {
        self.record("provider.start_authorization");
        self.require_available()?;
        *self.pending.lock().expect("pending authorization") = Some(pending);
        Ok(AuthorizationStarted {
            flow_id: "flow-test".to_owned(),
            authorization_url: "https://example.invalid/oauth".to_owned(),
            expires_at: Utc::now() + TimeDelta::minutes(10),
        })
    }

    async fn complete_authorization(
        &self,
        command: CompleteAuthorization,
    ) -> Result<PreparedAuthorizationCommit, ProviderAdminError> {
        self.record("provider.complete_authorization");
        self.require_available()?;
        let pending = self
            .pending
            .lock()
            .expect("pending authorization")
            .take()
            .ok_or_else(unsupported)?;
        if !pending.owner_binding().matches_context(&command.context) {
            return Err(ProviderAdminError::new(ProviderAdminErrorKind::NotFound));
        }
        let retry_pending = (*self
            .retry_authorization_after_abort
            .lock()
            .expect("authorization retry"))
        .then(|| pending.clone());
        let credential = match pending.target() {
            AuthorizationMutationTarget::Create { name } => {
                PreparedAuthorizationCredential::Create(Box::new(prepared_create(
                    self.kind.clone(),
                    name,
                )))
            }
            AuthorizationMutationTarget::Reauthorize { account_id } => {
                let mut account = account_record(self.kind.as_str());
                account.id = account_id.as_str().to_owned();
                PreparedAuthorizationCredential::Reauthorize(Box::new(
                    self.prepared_rotation(&account),
                ))
            }
        };
        let prepared = PreparedAuthorizationCommit::new(pending, credential);
        Ok(match retry_pending {
            Some(pending) => {
                prepared.with_authorization_guard(Box::new(RetryableAuthorizationGuard::new(
                    self.events.clone(),
                    Arc::clone(&self.pending),
                    pending,
                )))
            }
            None => prepared,
        })
    }

    async fn prepare_rotation(
        &self,
        command: PrepareCredentialRotation,
    ) -> Result<PreparedCredentialRotation, ProviderAdminError> {
        self.record("provider.prepare_rotation");
        self.require_available()?;
        Ok(self.prepared_rotation(&command.account))
    }

    async fn prepare_refresh(
        &self,
        command: PrepareCredentialRefresh,
    ) -> Result<PreparedCredentialRotation, ProviderAdminError> {
        self.record("provider.prepare_refresh");
        self.require_available()?;
        Ok(self.prepared_rotation(&command.account))
    }

    async fn account_configuration(
        &self,
        _: &ProviderAccountId,
    ) -> Result<Option<ProviderDocument>, ProviderAdminError> {
        Ok(Some(document()))
    }

    async fn read_quotas(
        &self,
        requests: &[ProviderQuotaReadRequest<'_>],
    ) -> Vec<Result<ProviderQuota, ProviderAdminError>> {
        self.record("provider.read_quotas");
        requests.iter().map(|_| self.quota_result()).collect()
    }

    async fn quota(
        &self,
        request: ProviderQuotaRequest,
    ) -> Result<ProviderQuota, ProviderAdminError> {
        if request.refresh {
            self.record("provider.quota");
            if let Some((store, account)) = self
                .quota_refresh_account
                .lock()
                .expect("quota refresh account")
                .take()
            {
                store.set_accounts(vec![account]);
            }
        }
        self.quota_requests
            .lock()
            .expect("provider quota requests")
            .push(request);
        self.quota_started.notify_one();
        let gate = self.quota_gate.lock().expect("quota gate").take();
        if let Some(gate) = gate {
            gate.await.expect("release paused quota");
        }
        self.quota_result()
    }

    async fn reset_credits(
        &self,
        _: &ProviderAccountId,
    ) -> Result<gateway_admin::model::provider_credentials::ProviderResetCredits, ProviderAdminError>
    {
        self.record("provider.reset_credits");
        self.require_available()?;
        self.reset_credit_query_started.notify_one();
        let gate = self.reset_credit_query_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }

        let credits = self.reset_credits.lock().unwrap().clone();
        Ok(
            gateway_admin::model::provider_credentials::ProviderResetCredits {
                available_count: credits.len() as u64,
                credits,
            },
        )
    }

    async fn consume_reset_credit(
        &self,
        command: ConsumeProviderResetCredit,
    ) -> Result<ProviderResetCreditResult, ProviderAdminError> {
        self.record("provider.consume_reset_credit");
        self.reset_credit_commands
            .lock()
            .expect("provider reset-credit commands")
            .push(command);
        self.reset_credit_consume_started.notify_one();
        let gate = self.reset_credit_consume_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        self.require_available()?;
        if let Some(kind) = self.reset_credit_failure.lock().unwrap().take() {
            return Err(ProviderAdminError::new(kind));
        }
        Ok(ProviderResetCreditResult {
            code: self.reset_credit_result.lock().unwrap().clone(),
            credit: None,
        })
    }

    fn quota_forecast_observation(
        &self,
        document: &ProviderDocument,
        _: &ProviderQuotaWindow,
    ) -> Option<gateway_admin::model::quota_forecast::QuotaForecastObservation> {
        let fields = document.expose_to_provider().expose_to_provider();
        Some(
            gateway_admin::model::quota_forecast::QuotaForecastObservation {
                used_percent: fields.get("percent")?.as_f64()?,
                reset_at: fields.get("reset")?.as_str()?.parse().ok()?,
                plan_type: fields.get("plan")?.as_str().map(str::to_owned),
            },
        )
    }

    async fn models(
        &self,
        _: &ProviderAccountId,
        _: bool,
    ) -> Result<ProviderModels, ProviderAdminError> {
        Ok(ProviderModels {
            models: Vec::new(),
            observed_at: None,
        })
    }

    async fn export_credentials(
        &self,
        credentials: Vec<ProviderExportCredentialInput>,
    ) -> Result<ProviderExport, ProviderAdminError> {
        self.record("provider.export");
        self.require_available()?;
        *self.export_inputs.lock().expect("export inputs") = credentials.clone();
        Ok(ProviderExport {
            provider_kind: self.kind.clone(),
            account_ids: credentials
                .into_iter()
                .map(|credential| {
                    ProviderAccountId::new(credential.account.id).expect("stored account ID")
                })
                .collect(),
            document: document(),
        })
    }
}

pub(super) struct FakeAccountStore {
    events: EventLog,
    accounts: Mutex<Vec<AccountRecord>>,
    account_after_probe: Mutex<Option<AccountRecord>>,
    fail_commit: Mutex<bool>,
    receipts: Mutex<
        std::collections::BTreeMap<
            gateway_admin::model::provider_credentials::AuthorizationReceiptKey,
            gateway_admin::model::provider_credentials::CredentialMutationResult,
        >,
    >,
    audit_requests: Mutex<Vec<String>>,
    import_settings: Mutex<Vec<Option<gateway_admin::model::accounts::AccountImportSettings>>>,
    quota_window_usage: Mutex<Vec<AccountUsageWindowResult>>,
    rolling_usage: Mutex<Vec<AccountUsage>>,
    pub(super) usage_queries: Mutex<Vec<(TimeRange, Vec<String>)>>,
    quota_window_queries: Mutex<Vec<AccountUsageWindowQuery>>,
    quota_forecast_history: Mutex<QuotaForecastHistory>,
    update_commands: Mutex<Vec<UpdateAccount>>,
    automation_before_save:
        Mutex<Option<gateway_admin::model::reset_credit_automation::ResetCreditAutomation>>,
    reset_credit_locks: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    lose_reset_credit_lock_on_check: Mutex<Option<usize>>,
    automations: Mutex<
        BTreeMap<String, gateway_admin::model::reset_credit_automation::ResetCreditAutomation>,
    >,
}

impl FakeAccountStore {
    fn insert_new_credential(&self, credential: &PreparedCredentialCreate) {
        let mut accounts = self.accounts.lock().unwrap();
        if accounts
            .iter()
            .any(|a| a.id == credential.account_id.as_str())
        {
            return;
        }
        let mut account = account_record(credential.provider_kind.as_str());
        account.id = credential.account_id.to_string();
        account
            .authentication_kind
            .clone_from(&credential.authentication_kind);
        account.enabled = credential.enabled;
        accounts.push(account);
    }

    pub(super) fn new(kind: &str, events: EventLog) -> Arc<Self> {
        Self::with_account(account_record(kind), events)
    }

    pub(super) fn with_account(account: AccountRecord, events: EventLog) -> Arc<Self> {
        Arc::new(Self {
            events,
            accounts: Mutex::new(vec![account]),
            account_after_probe: Mutex::new(None),
            fail_commit: Mutex::new(false),
            receipts: Mutex::new(Default::default()),
            audit_requests: Mutex::new(Vec::new()),
            import_settings: Mutex::new(Vec::new()),
            quota_window_usage: Mutex::new(Vec::new()),
            rolling_usage: Mutex::new(Vec::new()),
            usage_queries: Mutex::default(),
            quota_window_queries: Mutex::new(Vec::new()),
            quota_forecast_history: Mutex::new(QuotaForecastHistory::default()),
            update_commands: Mutex::new(Vec::new()),
            automation_before_save: Mutex::default(),
            reset_credit_locks: Mutex::default(),
            lose_reset_credit_lock_on_check: Mutex::default(),
            automations: Mutex::default(),
        })
    }

    pub(super) fn update_commands(&self) -> Vec<UpdateAccount> {
        self.update_commands
            .lock()
            .expect("update commands")
            .clone()
    }

    pub(super) fn fail_next_commit(&self) {
        *self.fail_commit.lock().expect("store failure") = true;
    }

    pub(super) fn import_settings(
        &self,
    ) -> Vec<Option<gateway_admin::model::accounts::AccountImportSettings>> {
        self.import_settings
            .lock()
            .expect("import settings")
            .clone()
    }

    pub(super) fn audit_requests(&self) -> Vec<String> {
        self.audit_requests.lock().expect("audit requests").clone()
    }

    pub(super) fn set_quota_window_usage(&self, usage: Vec<AccountUsageWindowResult>) {
        *self.quota_window_usage.lock().expect("quota window usage") = usage;
    }

    fn quota_window_queries(&self) -> Vec<AccountUsageWindowQuery> {
        self.quota_window_queries
            .lock()
            .expect("quota window queries")
            .clone()
    }

    pub(super) fn set_accounts(&self, accounts: Vec<AccountRecord>) {
        *self.accounts.lock().expect("accounts") = accounts;
    }

    fn set_account_after_probe(&self, account: AccountRecord) {
        *self
            .account_after_probe
            .lock()
            .expect("account after probe") = Some(account);
    }

    fn record(&self, event: &'static str) {
        self.events.lock().expect("store events").push(event);
    }

    fn require_commit(&self) -> AdminStoreResult<()> {
        let mut failure = self.fail_commit.lock().expect("store failure");
        if std::mem::take(&mut *failure) {
            Err(store_unavailable())
        } else {
            Ok(())
        }
    }

    fn record_context(&self, context: &MutationContext) {
        self.audit_requests
            .lock()
            .expect("audit requests")
            .push(context.request_id.clone());
    }

    fn page_item(account: AccountRecord) -> AccountPageItem {
        AccountPageItem {
            projection: account
                .display_status(
                    &AccountRuntimeSnapshot::default(),
                    std::time::SystemTime::now(),
                )
                .projection,
            model_cooldowns: Vec::new(),
            outbound_proxy_summary: None,
            platform_icon: None,
            protection_rules: Vec::new(),
            capacity: gateway_admin::model::accounts::AccountCapacity {
                used_slots: None,
                total_slots: account
                    .concurrency_limit
                    .map(|limit| u64::from(limit.get())),
            },
            account,
        }
    }
}

#[async_trait]
impl AccountStore for FakeAccountStore {
    async fn load_account_record(
        &self,
        account_id: &ProviderAccountId,
    ) -> AdminStoreResult<Option<AccountRecord>> {
        self.record("store.load_account_record");
        Ok(self
            .accounts
            .lock()
            .expect("accounts")
            .iter()
            .find(|account| account.id == account_id.as_str())
            .cloned())
    }

    async fn account_exists(&self, account_id: &str) -> AdminStoreResult<bool> {
        self.record("store.account_exists");
        Ok(self
            .accounts
            .lock()
            .expect("accounts")
            .iter()
            .any(|account| account.id == account_id))
    }

    async fn list_plugin_accounts(
        &self,
        _: gateway_admin::model::provider_credentials::PluginAccountListQuery,
    ) -> AdminStoreResult<gateway_admin::model::provider_credentials::PluginAccountPage> {
        Err(AdminStoreError::new(
            AdminStoreErrorKind::Unavailable,
            "plugin accounts",
            "unavailable",
        ))
    }

    async fn list_accounts(
        &self,
        _: AccountListQuery,
        _: gateway_admin::ports::store::AccountListContext<'_>,
    ) -> AdminStoreResult<AccountPage> {
        self.record("store.list_accounts");
        let accounts = self.accounts.lock().expect("accounts").clone();
        let total = accounts.len() as u64;
        Ok(AccountPage {
            config_revision: revision(1),
            items: accounts.into_iter().map(Self::page_item).collect(),
            total,
            summary: AccountSummary {
                total,
                normal: 1,
                quota_paused: 0,
                quota_exhausted: 0,
                rate_limited: 0,
                disabled: 0,
                error: 0,
            },
        })
    }

    async fn load_account(
        &self,
        account_id: &str,
        _: AccountRuntimeSnapshot,
    ) -> AdminStoreResult<Option<AccountPageItem>> {
        self.record("store.load_account");
        // probe 后的账号状态覆盖只对同一 id 生效；其余按账号列表查询
        let account = self
            .account_after_probe
            .lock()
            .expect("account after probe")
            .clone()
            .filter(|account| account.id == account_id)
            .or_else(|| {
                self.accounts
                    .lock()
                    .expect("accounts")
                    .iter()
                    .find(|account| account.id == account_id)
                    .cloned()
            });
        Ok(account.map(Self::page_item))
    }

    async fn load_account_usage(
        &self,
        range: TimeRange,
        ids: &[String],
    ) -> AdminStoreResult<Vec<AccountUsage>> {
        self.usage_queries
            .lock()
            .unwrap()
            .push((range, ids.to_vec()));
        Ok(self
            .rolling_usage
            .lock()
            .unwrap()
            .iter()
            .filter(|usage| ids.contains(&usage.account_id))
            .cloned()
            .collect())
    }

    async fn load_account_usage_by_windows(
        &self,
        windows: &[AccountUsageWindowQuery],
    ) -> AdminStoreResult<Vec<AccountUsageWindowResult>> {
        *self
            .quota_window_queries
            .lock()
            .expect("quota window queries") = windows.to_vec();
        Ok(self
            .quota_window_usage
            .lock()
            .expect("quota window usage")
            .clone())
    }

    async fn quota_documents(
        &self,
        _: &gateway_core::account::ProviderAccountId,
        _: &gateway_core::routing::ProviderKind,
        _: chrono::DateTime<chrono::Utc>,
        _: gateway_admin::model::observability::TimeRange,
        _: Option<&gateway_admin::model::quota_history::QuotaHistoryCursor>,
    ) -> AdminStoreResult<gateway_admin::model::quota_history::QuotaDocumentPage> {
        unreachable!("测试不读取历史额度文档")
    }

    async fn load_quota_forecast_history(
        &self,
        window: &AccountUsageWindowQuery,
    ) -> AdminStoreResult<QuotaForecastHistory> {
        self.quota_window_queries
            .lock()
            .unwrap()
            .push(window.clone());
        Ok(self.quota_forecast_history.lock().unwrap().clone())
    }

    async fn credential_details(
        &self,
        provider_kind: &ProviderKind,
        account_id: &ProviderAccountId,
    ) -> AdminStoreResult<Option<CredentialDetails>> {
        self.record("store.credential_details");
        let account = self
            .accounts
            .lock()
            .expect("accounts")
            .iter()
            .find(|account| {
                &account.provider_kind == provider_kind && account.id == account_id.as_str()
            })
            .cloned();
        Ok(account.map(|credential| CredentialDetails {
            config_revision: revision(1),
            credential,
        }))
    }

    async fn credential_details_by_id(
        &self,
        account_id: &ProviderAccountId,
    ) -> AdminStoreResult<Option<CredentialDetails>> {
        self.record("store.credential_details_by_id");
        let account = self
            .accounts
            .lock()
            .expect("accounts")
            .iter()
            .find(|account| account.id == account_id.as_str())
            .cloned();
        Ok(account.map(|credential| CredentialDetails {
            config_revision: revision(1),
            credential,
        }))
    }

    async fn builtin_account_identities(
        &self,
        ids: &[ProviderAccountId],
    ) -> AdminStoreResult<BTreeMap<String, BuiltinAccountIdentity>> {
        self.record("store.builtin_account_identities");
        Ok(self
            .accounts
            .lock()
            .unwrap()
            .iter()
            .filter(|account| ids.iter().any(|id| id.as_str() == account.id))
            .map(|account| {
                (
                    account.id.clone(),
                    BuiltinAccountIdentity {
                        provider_kind: account.provider_kind.clone(),
                        authentication_kind: account.authentication_kind.clone(),
                    },
                )
            })
            .collect())
    }

    async fn load_credentials_for_export(
        &self,
        provider_kind: &ProviderKind,
        selected: &[(ProviderAccountId, String)],
    ) -> AdminStoreResult<Vec<ProviderExportCredentialInput>> {
        self.record("store.load_credentials_for_export");
        let accounts = self.accounts.lock().expect("accounts");
        selected
            .iter()
            .map(|(id, auth)| {
                let account = accounts
                    .iter()
                    .find(|account| {
                        account.id == id.as_str()
                            && &account.provider_kind == provider_kind
                            && &account.authentication_kind == auth
                    })
                    .ok_or_else(|| {
                        AdminStoreError::new(
                            AdminStoreErrorKind::NotFound,
                            "test account",
                            "credential not found",
                        )
                    })?;
                Ok(ProviderExportCredentialInput {
                    account: account.clone(),
                    provider_material: document(),
                })
            })
            .collect()
    }

    async fn load_credential_for_plugin(
        &self,
        account_id: &ProviderAccountId,
    ) -> AdminStoreResult<Option<ProviderExportCredentialInput>> {
        self.record("store.load_credential_for_plugin");
        Ok(self
            .accounts
            .lock()
            .expect("accounts")
            .iter()
            .find(|account| account.id == account_id.as_str())
            .cloned()
            .map(|account| ProviderExportCredentialInput {
                account,
                provider_material: document(),
            }))
    }

    async fn commit_credential_import(
        &self,
        command: CredentialImportCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<CredentialImportResult> {
        self.import_settings
            .lock()
            .expect("import settings")
            .push(command.settings);
        self.record("store.commit_import");
        self.record_context(context);
        self.require_commit()?;
        for credential in &command.prepared.credentials {
            self.insert_new_credential(credential);
        }
        Ok(CredentialImportResult {
            created_ids: command
                .prepared
                .credentials
                .iter()
                .map(|c| c.account_id.clone())
                .collect(),
            config_revision: revision(2),
            credential_ids: command
                .prepared
                .credentials
                .into_iter()
                .map(|credential| credential.account_id)
                .collect(),
        })
    }

    async fn commit_authorization(
        &self,
        command: AuthorizationCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<gateway_admin::model::provider_credentials::AuthorizationCommitResult>
    {
        self.import_settings
            .lock()
            .expect("import settings")
            .push(command.settings);
        if let Some(result) = self.receipts.lock().unwrap().get(&command.key).cloned() {
            return Ok(
                gateway_admin::model::provider_credentials::AuthorizationCommitResult {
                    result,
                    change: None,
                },
            );
        }
        self.record("store.commit_authorization");
        self.record_context(context);
        self.require_commit()?;
        let (account_id, credential_revision, change) = match command.credential {
            AuthorizationCredentialCommit::Create(credential) => {
                self.insert_new_credential(&credential);
                (credential.account_id, None, CredentialChange::Created)
            }
            AuthorizationCredentialCommit::Reauthorize(credential) => (
                credential.account_id,
                Some(revision(credential.expected_credential_revision.get() + 1)),
                CredentialChange::Updated,
            ),
        };
        let result = CredentialMutationResult {
            config_revision: revision(2),
            account_id,
            credential_revision,
        };
        self.receipts
            .lock()
            .unwrap()
            .insert(command.key, result.clone());
        Ok(
            gateway_admin::model::provider_credentials::AuthorizationCommitResult {
                result,
                change: Some(change),
            },
        )
    }

    async fn authorization_receipt(
        &self,
        key: &gateway_admin::model::provider_credentials::AuthorizationReceiptKey,
    ) -> AdminStoreResult<Option<CredentialMutationResult>> {
        Ok(self.receipts.lock().unwrap().get(key).cloned())
    }

    async fn commit_credential_rotation(
        &self,
        command: CredentialRotationCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<CredentialMutationResult> {
        self.record("store.commit_rotation");
        self.record_context(context);
        self.require_commit()?;
        Ok(rotation_result(command))
    }

    async fn commit_credential_refresh(
        &self,
        command: CredentialRotationCommit,
        context: &MutationContext,
    ) -> AdminStoreResult<CredentialMutationResult> {
        self.record("store.commit_refresh");
        self.record_context(context);
        self.require_commit()?;
        Ok(rotation_result(command))
    }

    async fn update_account(
        &self,
        command: UpdateAccount,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountUpdateResult> {
        self.record("store.update_account");
        self.record_context(context);
        self.require_commit()?;
        self.update_commands
            .lock()
            .expect("update commands")
            .push(command.clone());
        Ok(AccountUpdateResult {
            config_revision: revision(2),
            account_id: ProviderAccountId::new(command.account_id).expect("account ID"),
        })
    }

    async fn recover_account(
        &self,
        account_id: &ProviderAccountId,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountUpdateResult> {
        self.record("store.recover_account");
        self.record_context(context);
        self.require_commit()?;
        let mut accounts = self.accounts.lock().expect("accounts");
        if let Some(account) = accounts
            .iter_mut()
            .find(|account| account.id == account_id.as_str())
        {
            account.enabled = true;
            account.credential_state = CredentialState::Ready;
            account.quota = QuotaState::allowed(std::time::SystemTime::now());
            account.last_error_reason = None;
            account.last_error_message = None;
        }
        Ok(AccountUpdateResult {
            config_revision: revision(2),
            account_id: account_id.clone(),
        })
    }

    async fn batch_update_accounts(
        &self,
        command: BatchUpdateAccounts,
        _: gateway_admin::model::accounts::PreparedQuotaPauses,
        context: &MutationContext,
    ) -> AdminStoreResult<AccountsUpdateResult> {
        self.record("store.batch_update_accounts");
        self.record_context(context);
        self.require_commit()?;
        if let Some(enabled) = command.enabled {
            for account in self.accounts.lock().expect("accounts").iter_mut() {
                if command.account_ids.contains(&account.id) {
                    account.enabled = enabled;
                }
            }
        }
        Ok(AccountsUpdateResult {
            config_revision: revision(2),
            account_ids: command
                .account_ids
                .into_iter()
                .map(|id| ProviderAccountId::new(id).expect("account ID"))
                .collect(),
        })
    }

    async fn delete_accounts(
        &self,
        _: DeleteAccounts,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        self.record("store.delete");
        self.record_context(context);
        self.require_commit()?;
        Ok(revision(2))
    }

    async fn record_credential_export(
        &self,
        _: &[ProviderAccountId],
        context: &MutationContext,
    ) -> AdminStoreResult<()> {
        self.record("store.audit_export");
        self.record_context(context);
        self.require_commit()
    }
}

#[derive(Default)]
struct StaticSettingsStore {
    reset_credit_on_low_weekly_quota: bool,
    reset_credit_also_on_expiry: bool,
    reset_credit_max_weekly_remaining_percent: Option<u32>,
}

#[async_trait]
impl SettingsStore for StaticSettingsStore {
    async fn load_pricing(&self) -> AdminStoreResult<gateway_admin::model::pricing::StoredPricing> {
        Ok(Default::default())
    }
    async fn sync_pricing(
        &self,
        _: gateway_admin::model::pricing::PricingSyncChanges,
        _: &MutationContext,
    ) -> AdminStoreResult<gateway_admin::model::Revision> {
        panic!("unexpected pricing sync")
    }
    async fn update_pricing(
        &self,
        _: gateway_admin::model::pricing::UpdatePricing,
        _: &MutationContext,
    ) -> AdminStoreResult<gateway_admin::model::Revision> {
        panic!("unexpected pricing update")
    }
    async fn load_runtime_settings(&self) -> AdminStoreResult<RuntimeSettings> {
        Ok(RuntimeSettings {
            request_profiles: Default::default(),
            config_revision: revision(1),
            model_mappings: Default::default(),
            rotation_strategy: RotationStrategy::Smart,
            updated_at: Utc::now(),
            values: gateway_admin::model::settings::RuntimeSettingsValues {
                provider_settings: Default::default(),
                openai_websocket_pool: Default::default(),
                openai_request_settings: gateway_core::settings::OpenAiRequestSettings {
                    oauth_guardian_review_model: false,
                    ..Default::default()
                },
                codex_privacy_policy: Default::default(),
                request_location_enabled: false,
                request_location: Default::default(),
                refresh_margin_seconds: 300,
                refresh_concurrency: 2,
                max_concurrent_per_account: 1,
                max_rpm_per_account: 0,
                max_waiting_per_key: 0,
                max_waiting_per_account: 0,
                key_queue_timeout_seconds: 30,
                account_queue_timeout_seconds: 30,
                switch_account_on_queue_failure: false,
                max_same_account_retries: 3,
                max_retry_after_seconds: 240,
                overload_wait_action: gateway_core::settings::OverloadWaitAction::SwitchAccount,
                overload_retry_delays_seconds: vec![30, 60, 120],
                openai_guardian_reserved_concurrency: 0,
                account_affinity: gateway_core::account::AccountAffinity::Strict,
                migrate_session_on_account_loss: true,
                max_account_rotations: 3,
                session_affinity_ttl_hours: 24,
                responses_max_decompressed_body_bytes: 64 * 1024 * 1024,
                smart_scheduling: gateway_core::account::SmartSchedulingConfig::default(),
                quota_reset_window_weights: gateway_core::account::QuotaResetConfig::default(),
                require_codex_client: false,
                min_codex_desktop_version: None,
                min_codex_cli_version: None,
                usage_retention_days: 30,
                ops_event_retention_days: 30,
                audit_retention_days: 30,
                prompt_rewrite_rules: Vec::new(),
                session_error_protection: Default::default(),
                account_error_protection: gateway_core::account::AccountErrorProtection::default(),
                account_warmup_enabled: false,
                account_warmup_cron: "0 8 * * *".to_owned(),
                account_warmup_model: None,
                reset_credit_lead_minutes: 10,
                reset_credit_on_low_weekly_quota: self.reset_credit_on_low_weekly_quota,
                reset_credit_also_on_expiry: self.reset_credit_also_on_expiry,
                reset_credit_max_weekly_remaining_percent: self
                    .reset_credit_max_weekly_remaining_percent,
            },
        })
    }

    async fn admin_api_key_exists(&self) -> AdminStoreResult<bool> {
        Err(store_unavailable())
    }

    async fn replace_runtime_settings(
        &self,
        _: ReplaceRuntimeSettings,
        _: &MutationContext,
    ) -> AdminStoreResult<RuntimeSettings> {
        Err(store_unavailable())
    }

    async fn replace_admin_api_key(
        &self,
        _: AdminApiKey,
        _: &MutationContext,
    ) -> AdminStoreResult<AdminApiKeyMutation> {
        Err(store_unavailable())
    }

    async fn delete_admin_api_key(
        &self,
        _: &MutationContext,
    ) -> AdminStoreResult<AdminApiKeyMutation> {
        Err(store_unavailable())
    }
}

struct RecordingGuard {
    events: EventLog,
    finished: bool,
}

impl RecordingGuard {
    fn new(events: EventLog) -> Self {
        Self {
            events,
            finished: false,
        }
    }
}

impl CredentialCommitGuard for RecordingGuard {
    fn finish(mut self: Box<Self>) {
        self.events
            .lock()
            .expect("guard events")
            .push("guard.finish");
        self.finished = true;
    }
}

impl Drop for RecordingGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.events.lock().expect("guard events").push("guard.drop");
        }
    }
}

struct RetryableAuthorizationGuard {
    events: EventLog,
    pending: Arc<Mutex<Option<PendingAuthorizationMutation>>>,
    authorization: PendingAuthorizationMutation,
}

impl RetryableAuthorizationGuard {
    fn new(
        events: EventLog,
        pending: Arc<Mutex<Option<PendingAuthorizationMutation>>>,
        authorization: PendingAuthorizationMutation,
    ) -> Self {
        Self {
            events,
            pending,
            authorization,
        }
    }
}

#[async_trait]
impl AuthorizationCommitGuard for RetryableAuthorizationGuard {
    async fn commit(self: Box<Self>) -> Result<(), AdminError> {
        self.events
            .lock()
            .expect("authorization guard events")
            .push("authorization_guard.commit");
        Ok(())
    }

    async fn abort(self: Box<Self>) -> Result<(), AdminError> {
        let Self {
            events,
            pending,
            authorization,
        } = *self;
        *pending.lock().expect("pending authorization") = Some(authorization);
        events
            .lock()
            .expect("authorization guard events")
            .push("authorization_guard.abort");
        Ok(())
    }
}

#[test]
fn provider_registry_should_resolve_custom_kind_without_central_match() {
    let provider = FakeProviderAdmin::new("custom-provider", events());
    let registry = ProviderAdminRegistry::new([provider as Arc<dyn ProviderAdmin>])
        .expect("provider registry");
    let resolved = registry
        .require(&ProviderKind::new("custom-provider").expect("provider kind"))
        .expect("registered provider");
    assert_eq!(resolved.provider_kind().as_str(), "custom-provider");
}

#[test]
fn provider_registry_should_reject_duplicate_kind() {
    let first = FakeProviderAdmin::new("duplicate", events());
    let second = FakeProviderAdmin::new("duplicate", events());
    let result = ProviderAdminRegistry::new([
        first as Arc<dyn ProviderAdmin>,
        second as Arc<dyn ProviderAdmin>,
    ]);
    assert!(matches!(
        result,
        Err(error) if error.kind() == ProviderAdminErrorKind::Conflict
    ));
}

#[tokio::test]
async fn connection_test_should_probe_unavailable_account() {
    let provider = FakeProviderAdmin::new("xai", events());
    let mut account = account_record("xai");
    account.quota = QuotaState::exhausted(
        QuotaEvidence::UsageLimitReached,
        std::time::SystemTime::now(),
        None,
    );
    let store = FakeAccountStore::with_account(account, events());
    let services =
        accounts_service_with_probe(provider, store, Arc::new(FailingAccountProbe)).await;

    let events = services
        .accounts()
        .test_connection(
            AccountProbeTarget::ConnectionTest(
                ProviderAccountId::new("acct_test").expect("account ID"),
            ),
            gateway_core::routing::UpstreamModelId::new("grok-4.5").expect("model"),
        )
        .await
        .expect("connection test stream")
        .collect::<Vec<_>>()
        .await;

    assert!(matches!(
        events.last(),
        Some(AccountConnectionTestEvent::Failed {
            source: AccountProbeErrorSource::Upstream,
            gateway_error_code: GatewayErrorKind::RateLimited,
            send_state: Some(UpstreamSendState::NotSent),
            message,
            provider_error_code: Some(code),
            provider_error_type: Some(error_type),
            ..
        }) if message == "included usage exhausted"
            && code == "usage_exhausted"
            && error_type == "invalid_request_error"
    ));
}

#[tokio::test]
async fn connection_test_rate_limited_probe_returns_provider_failure() {
    let events = events();
    let provider = FakeProviderAdmin::new("xai", events.clone());
    let store = FakeAccountStore::new("xai", events);
    let probe = Arc::new(FreeModelQuotaProbe {
        store: Arc::clone(&store),
    });
    let services = accounts_service_with_probe(provider, store, probe).await;

    let events = services
        .accounts()
        .test_connection(
            AccountProbeTarget::ConnectionTest(
                ProviderAccountId::new("acct_test").expect("account ID"),
            ),
            gateway_core::routing::UpstreamModelId::new("grok-4.5").expect("model"),
        )
        .await
        .expect("connection test stream")
        .collect::<Vec<_>>()
        .await;

    assert!(matches!(
        events.last(),
        Some(AccountConnectionTestEvent::Failed {
            source: AccountProbeErrorSource::Provider,
            gateway_error_code: GatewayErrorKind::RateLimited,
            send_state: Some(UpstreamSendState::NotSent),
            message,
            ..
        })
        if message == "xAI free model quota is exhausted"
    ));
}

#[tokio::test]
async fn connection_test_should_preserve_disabled_account_status() {
    let provider = FakeProviderAdmin::new("xai", events());
    let mut account = account_record("xai");
    account.enabled = false;
    let store = FakeAccountStore::with_account(account, events());
    let services =
        accounts_service_with_probe(provider, store, Arc::new(FailingAccountProbe)).await;

    let events = services
        .accounts()
        .test_connection(
            AccountProbeTarget::ConnectionTest(
                ProviderAccountId::new("acct_test").expect("account ID"),
            ),
            gateway_core::routing::UpstreamModelId::new("grok-4.5").expect("model"),
        )
        .await
        .expect("connection test stream")
        .collect::<Vec<_>>()
        .await;

    assert!(matches!(
        events.last(),
        Some(AccountConnectionTestEvent::Failed { .. })
    ));
}

#[tokio::test]
async fn paused_proxy_rejects_outbound_operations_without_losing_cached_data() {
    use gateway_admin::model::{
        AdminErrorKind, accounts::AccountStatus, provider_credentials::StartAuthorization,
    };

    let calls = events();
    let provider = FakeProviderAdmin::new("openai", calls.clone());
    let account = paused_account("openai");
    let id = ProviderAccountId::new(account.id.clone()).unwrap();
    let store = FakeAccountStore::with_account(account, calls.clone());
    let services = accounts_service(provider.clone(), store).await;
    let accounts = services.accounts();
    let ctx = context("paused");
    let cached = accounts.quota(&id, false).await.unwrap();
    assert!(cached.account.enabled);
    assert_eq!(cached.projection.status, AccountStatus::Disabled);
    accounts.models(&id, false).await.unwrap();

    let credentials = services
        .credentials()
        .for_provider(provider.provider_kind())
        .unwrap();
    for error in [
        accounts.quota(&id, true).await.err(),
        accounts.models(&id, true).await.err(),
        accounts.refresh(&ctx, id.clone()).await.err(),
        accounts.personal_info(&id).await.err(),
        accounts.reset_credits(&ctx, id.clone()).await.err(),
        credentials
            .start_authorization(StartAuthorization {
                context: ctx.clone(),
                name: String::new(),
                reauthorization: Some(id.clone()),
                outbound_proxy: None,
            })
            .await
            .err(),
        accounts
            .test_connection(
                AccountProbeTarget::ConnectionTest(id),
                gateway_core::routing::UpstreamModelId::new("model").unwrap(),
            )
            .await
            .err(),
    ] {
        assert_eq!(
            error.map(|error| error.kind()),
            Some(AdminErrorKind::Conflict)
        );
    }
    assert!(
        provider
            .quota_requests()
            .iter()
            .all(|request| !request.refresh)
    );
    assert!(
        !recorded(&calls)
            .iter()
            .any(|event| event.starts_with("provider."))
    );
}

#[tokio::test]
async fn export_count_limit_is_public_without_exposing_credential_ids() {
    let calls = events();
    let services = accounts_service(
        FakeProviderAdmin::new("openai", calls.clone()),
        FakeAccountStore::new("openai", calls.clone()),
    )
    .await;
    let ids = vec![ProviderAccountId::new("acct_private").unwrap(); 201];
    let error = services
        .accounts()
        .export(&context("export-limit"), ids)
        .await
        .unwrap_err();
    let problem = serde_json::to_value(error.problem()).unwrap();
    assert_eq!(problem["type"], "/problems/account/export-count-invalid");
    assert_eq!(problem["params"], json!({ "limit": 200 }));
    assert!(!problem.to_string().contains("acct_private"));
    assert!(recorded(&calls).is_empty());
}

#[tokio::test]
async fn unsupported_account_export_stops_before_loading_credentials() {
    let calls = events();
    let supported = FakeProviderAdmin::new("openai", calls.clone());
    supported.capabilities.lock().unwrap().credential_export = true;
    let unsupported = FakeProviderAdmin::new("fixture", calls.clone());
    let store = FakeAccountStore::new("openai", calls.clone());
    let mut another = account_record("fixture");
    another.id = "acct_unsupported".into();
    store.accounts.lock().unwrap().push(another);
    let services = super::AdminHarness::new()
        .accounts(store)
        .provider(supported)
        .provider(unsupported)
        .build()
        .await;
    let export = services.accounts();
    for (second, expected) in [
        (
            "acct_unsupported",
            gateway_admin::model::AdminErrorKind::Invalid,
        ),
        (
            "acct_missing",
            gateway_admin::model::AdminErrorKind::NotFound,
        ),
    ] {
        calls.lock().unwrap().clear();
        let result = export
            .export(
                &context("export-unsupported"),
                vec![
                    ProviderAccountId::new("acct_test").unwrap(),
                    ProviderAccountId::new(second).unwrap(),
                ],
            )
            .await;
        assert_eq!(result.unwrap_err().kind(), expected);
        assert_eq!(*calls.lock().unwrap(), ["store.builtin_account_identities"]);
    }
}

#[tokio::test]
async fn accounts_export_should_pass_store_loaded_timestamps_and_material_to_provider() {
    let provider = FakeProviderAdmin::new("openai", events());
    provider.capabilities.lock().unwrap().credential_export = true;
    let store = FakeAccountStore::new("openai", events());
    let expected = store.accounts.lock().expect("accounts")[0].clone();
    let mut second = expected.clone();
    second.id = "acct_second".into();
    store.accounts.lock().unwrap().push(second.clone());
    let services = accounts_service(provider.clone(), store.clone()).await;
    let ids = vec![
        ProviderAccountId::new(second.id.clone()).unwrap(),
        ProviderAccountId::new(expected.id.clone()).unwrap(),
    ];
    services
        .accounts()
        .export(&context("export-complete-input"), ids.clone())
        .await
        .expect("export credentials");

    let inputs = provider.export_inputs();
    assert_eq!(
        inputs
            .iter()
            .map(|input| &input.account.id)
            .collect::<Vec<_>>(),
        [&second.id, &expected.id]
    );
    let input = inputs.first().expect("provider export input");
    assert_eq!(
        (
            input.account.created_at,
            input.account.updated_at,
            &input.provider_material,
        ),
        (second.created_at, second.updated_at, &document()),
    );

    store.fail_next_commit();
    let error = services
        .accounts()
        .export(&context("export-failed-audit"), ids)
        .await
        .unwrap_err();
    assert_eq!(
        error.kind(),
        gateway_admin::model::AdminErrorKind::Unavailable
    );
}

#[tokio::test]
async fn accounts_refresh_should_keep_guard_through_store_commit() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    let services = super::AdminHarness::new()
        .provider(provider)
        .accounts(store.clone())
        .snapshot(Arc::new(RecordingAccountPublication(events.clone())))
        .build()
        .await;

    let result = services
        .accounts()
        .refresh(
            &context("refresh-request"),
            ProviderAccountId::new("acct_test").expect("account ID"),
        )
        .await
        .expect("refresh credential");
    assert_eq!(result.config_revision, revision(2));
    assert_eq!(result.account.account.provider_kind.as_str(), "openai");
    assert_eq!(
        result.account.projection.status,
        gateway_admin::model::accounts::AccountStatus::Normal
    );

    assert_eq!(
        recorded(&events),
        [
            "store.load_account",
            "provider.prepare_refresh",
            "store.commit_refresh",
            "guard.finish",
            "provider.account_facts_changed",
            "snapshot.publish_committed",
            "store.load_account",
        ]
    );
    assert_eq!(store.audit_requests(), ["refresh-request"]);
}

#[tokio::test]
async fn plugin_account_save_publishes_native_credential_change() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    let snapshot = Arc::new(RecordingAccountPublication(events.clone()));
    let access = gateway_admin::initialize_plugin_accounts(
        ProviderAdminRegistry::new([provider.clone() as Arc<dyn ProviderAdmin>]).unwrap(),
        store.clone(),
        snapshot,
        None,
    );
    let result = access
        .save(
            PreparedPluginAccountSave::Replace {
                facts: plugin_rotation_facts(&account_record("openai")),
                authentication_kind: "oauth".to_owned(),
            },
            &context("plugin-explicit-save"),
        )
        .await
        .expect("save prepared plugin account facts");
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        provider.quota_started.notified(),
    )
    .await
    .expect("start post-commit quota observation");
    assert_eq!(result.account_id.as_str(), "acct_test");
    assert_eq!(result.credential_revision, revision(2));
    assert_eq!(store.audit_requests(), ["plugin-explicit-save"]);
    assert_eq!(
        recorded(&events),
        [
            "store.credential_details",
            "store.commit_rotation",
            "provider.account_facts_changed",
            "snapshot.publish_committed",
            "store.load_account_record",
            "provider.quota"
        ]
    );
}

#[tokio::test]
async fn plugin_account_reads_resolve_the_authoritative_provider_from_the_account_id() {
    let events = events();
    let store = FakeAccountStore::new("xai", events.clone());
    // 读取端口不能让调用方提供或伪造 Provider；注册表中即使只有另一 Provider，
    // 也必须按 Store 中该 account ID 的权威事实返回
    let registered_provider = FakeProviderAdmin::new("openai", events.clone());
    let access = gateway_admin::initialize_plugin_accounts(
        ProviderAdminRegistry::new([registered_provider as Arc<dyn ProviderAdmin>]).unwrap(),
        store,
        Arc::new(RecordingAccountPublication(events.clone())),
        None,
    );
    let account_id = ProviderAccountId::new("acct_test").expect("account ID");

    let runtime = access
        .get_runtime(&account_id)
        .await
        .expect("load plugin account runtime");
    let credential = access
        .get_credential(&account_id)
        .await
        .expect("load plugin account credential");

    assert_eq!(runtime.provider_kind.as_str(), "xai");
    assert_eq!(credential.account.provider_kind.as_str(), "xai");
    assert_eq!(credential.account.id, account_id.as_str());
    assert_eq!(
        recorded(&events),
        [
            "store.credential_details_by_id",
            "store.load_credential_for_plugin",
        ]
    );
}

pub(super) struct RecordingAccountPublication(pub(super) EventLog);

impl gateway_core::runtime::SnapshotControl for RecordingAccountPublication {
    fn publish_committed(
        &self,
        revision: gateway_core::routing::ConfigRevision,
    ) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            assert_eq!(revision.get(), 2);
            self.0.lock().unwrap().push("snapshot.publish_committed");
        })
    }
}

#[tokio::test]
async fn plugin_account_save_rejects_stale_authentication_kind_before_commit() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    let access = gateway_admin::initialize_plugin_accounts(
        ProviderAdminRegistry::new([provider as Arc<dyn ProviderAdmin>]).unwrap(),
        store.clone(),
        Arc::new(RecordingAccountPublication(events.clone())),
        None,
    );

    let error = access
        .save(
            PreparedPluginAccountSave::Replace {
                facts: plugin_rotation_facts(&account_record("openai")),
                authentication_kind: "api_key".to_owned(),
            },
            &context("plugin-stale-auth-kind"),
        )
        .await
        .expect_err("authentication kind change must be rejected");

    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Conflict);
    assert_eq!(recorded(&events), ["store.credential_details"]);
    assert!(store.audit_requests().is_empty());
}

#[tokio::test]
async fn accounts_quota_refresh_should_return_the_updated_account_status() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let mut account = account_record("openai");
    account.quota = QuotaState::exhausted(
        QuotaEvidence::UsageLimitReached,
        std::time::SystemTime::now(),
        None,
    );
    let store = FakeAccountStore::with_account(account.clone(), events.clone());
    account.quota = QuotaState::allowed(std::time::SystemTime::now());
    *provider
        .quota_refresh_account
        .lock()
        .expect("quota refresh account") = Some((store.clone(), account));

    let result = accounts_service(provider.clone(), store.clone())
        .await
        .accounts()
        .quota(
            &ProviderAccountId::new("acct_test").expect("account ID"),
            true,
        )
        .await
        .expect("refresh quota");

    assert_eq!(
        result.account.quota.access(),
        gateway_core::account::QuotaAccessState::Allowed
    );
    assert_eq!(
        result.projection.status,
        gateway_admin::model::accounts::AccountStatus::Normal
    );
    assert_eq!(
        recorded(&events),
        ["store.load_account", "provider.quota", "store.load_account"]
    );
    assert_eq!(store.usage_queries.lock().unwrap().len(), 1);
    assert!(matches!(provider.quota_requests().as_slice(), [request] if request.refresh));
}

#[tokio::test]
async fn accounts_recover_should_commit_facts_then_return_normal_account() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let mut account = account_record("openai");
    account.credential_state = CredentialState::Invalid;
    account.quota = QuotaState::exhausted(
        QuotaEvidence::UsageLimitReached,
        std::time::SystemTime::now(),
        None,
    );
    account.last_error_reason = Some(gateway_core::account::AccountErrorReason::CredentialInvalid);
    account.last_error_message = Some("invalid credential".to_owned());
    let store = FakeAccountStore::with_account(account, events.clone());
    let services = accounts_service(provider, store.clone()).await;

    let result = services
        .accounts()
        .recover(
            &context("recover-request"),
            ProviderAccountId::new("acct_test").expect("account ID"),
        )
        .await
        .expect("recover account");

    assert_eq!(result.config_revision, revision(2));
    assert!(result.account.account.enabled);
    assert_eq!(
        result.account.account.credential_state,
        CredentialState::Ready
    );
    assert_eq!(
        result.account.account.quota.access(),
        gateway_core::account::QuotaAccessState::Allowed
    );
    assert_eq!(
        result.account.projection.status,
        gateway_admin::model::accounts::AccountStatus::Normal
    );
    assert_eq!(
        recorded(&events),
        [
            "store.load_account",
            "store.recover_account",
            "provider.account_facts_changed",
            "store.load_account",
        ]
    );
    assert_eq!(store.audit_requests(), ["recover-request"]);
}

#[tokio::test]
async fn accounts_recover_disabled_should_only_enable_scheduling_and_preserve_quota() {
    for has_error in [false, true] {
        let events = events();
        let provider = FakeProviderAdmin::new("openai", events.clone());
        let mut account = account_record("openai");
        account.enabled = false;
        if has_error {
            account.credential_state = CredentialState::Invalid;
            account.last_error_reason =
                Some(gateway_core::account::AccountErrorReason::CredentialInvalid);
            account.last_error_message = Some("invalid credential".to_owned());
            account.quota = QuotaState::exhausted(
                QuotaEvidence::UsageLimitReached,
                std::time::SystemTime::now(),
                None,
            );
        }
        let quota = ProviderQuota {
            upstream: None,
            credits: None,
            observed_at: Some(Utc::now()),
            windows: vec![ProviderQuotaWindow {
                upstream: None,
                key: "primary".to_owned(),
                group: "shortTerm".to_owned(),
                label: "5小时限额".to_owned(),
                limit_id: None,
                limit_name: None,
                role: None,
                local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
                window_seconds: Some(5 * 60 * 60),
                used_percent: Some(92.0),
                reset_at: Some(Utc::now() + TimeDelta::hours(1)),
                limit_reached: false,
                local_usage: None,
                provider_data: None,
            }],
            ..empty_quota()
        };
        provider.set_quota(quota.clone());
        let store = FakeAccountStore::with_account(account.clone(), events.clone());
        let services = accounts_service(provider.clone(), store.clone()).await;

        let result = services
            .accounts()
            .recover(
                &context("enable-request"),
                ProviderAccountId::new("acct_test").expect("account ID"),
            )
            .await
            .expect("enable disabled account");

        account.enabled = true;
        assert_eq!(result.config_revision, revision(2));
        assert_eq!(result.account.account, account);
        assert_eq!(result.account.quota, quota);
        assert_eq!(
            result.account.projection.status,
            if has_error {
                gateway_admin::model::accounts::AccountStatus::Error
            } else {
                gateway_admin::model::accounts::AccountStatus::Normal
            }
        );
        assert_eq!(
            recorded(&events),
            [
                "store.load_account",
                "store.batch_update_accounts",
                "provider.account_facts_changed",
                "store.load_account",
            ]
        );
        assert_eq!(store.audit_requests(), ["enable-request"]);
        let requests = provider.quota_requests();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].refresh);
    }
}

#[tokio::test]
async fn accounts_recover_disabled_should_not_publish_when_enabling_fails() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let mut account = account_record("openai");
    account.enabled = false;
    let store = FakeAccountStore::with_account(account.clone(), events.clone());
    store.fail_next_commit();
    let services = accounts_service(provider, store.clone()).await;

    let result = services
        .accounts()
        .recover(
            &context("enable-failed"),
            ProviderAccountId::new("acct_test").expect("account ID"),
        )
        .await;

    assert!(result.is_err());
    assert_eq!(*store.accounts.lock().expect("accounts"), [account]);
    assert_eq!(
        recorded(&events),
        ["store.load_account", "store.batch_update_accounts"]
    );
}

#[tokio::test]
async fn accounts_update_should_commit_then_release_disabled_account_and_publish_facts() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::with_account(paused_account("openai"), events.clone());
    let services = accounts_service(provider, store.clone()).await;

    let result = services
        .accounts()
        .update(
            &context("update-request"),
            UpdateAccount {
                platform_icon: None,
                name: None,
                notes: None,
                model_access: Default::default(),
                outbound_proxy: None,
                account_id: "acct_test".to_owned(),
                enabled: false,
                concurrency_limit: None,
                rpm_limit: None,
                weight: gateway_core::account::AccountWeight::DEFAULT,
                group_ids: Vec::new(),
            },
        )
        .await
        .expect("update account");

    assert_eq!(result.config_revision, revision(2));
    assert_eq!(
        recorded(&events),
        [
            "store.load_account",
            "store.update_account",
            "provider.account_unavailable",
            "provider.account_facts_changed",
        ]
    );
    assert_eq!(store.audit_requests(), ["update-request"]);
}

#[tokio::test]
async fn accounts_update_should_not_notify_provider_when_store_commit_fails() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    store.fail_next_commit();
    let services = accounts_service(provider, store).await;

    services
        .accounts()
        .update(
            &context("update-failure"),
            UpdateAccount {
                platform_icon: None,
                name: None,
                notes: None,
                model_access: Default::default(),
                outbound_proxy: None,
                account_id: "acct_test".to_owned(),
                enabled: false,
                concurrency_limit: None,
                rpm_limit: None,
                weight: gateway_core::account::AccountWeight::DEFAULT,
                group_ids: Vec::new(),
            },
        )
        .await
        .expect_err("failed account update");

    assert_eq!(
        recorded(&events),
        ["store.load_account", "store.update_account"]
    );
}

#[tokio::test]
async fn accounts_batch_update_should_commit_once_and_notify_each_provider() {
    let events = events();
    let openai = FakeProviderAdmin::new("openai", events.clone());
    let xai = FakeProviderAdmin::new("xai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    let mut openai_account = account_record("openai");
    openai_account.id = "acct_openai".to_owned();
    let mut xai_account = account_record("xai");
    xai_account.id = "acct_xai".to_owned();
    store.set_accounts(vec![openai_account, xai_account]);
    let services = super::AdminHarness::new()
        .accounts(store.clone())
        .snapshot(Arc::new(RecordingAccountPublication(events.clone())))
        .settings(Arc::new(StaticSettingsStore::default()))
        .provider(openai)
        .provider(xai)
        .probe(Arc::new(SuccessfulAccountProbe))
        .build()
        .await;

    let result = services
        .accounts()
        .batch_update(
            &context("batch-update-request"),
            BatchUpdateAccounts {
                quota_settings: None,
                auto_use_quota_credits: None,
                model_access: Default::default(),
                outbound_proxy: None,
                account_ids: vec!["acct_openai".to_owned(), "acct_xai".to_owned()],
                enabled: Some(false),
                concurrency_limit: Some(None),
                rpm_limit: None,
                weight: Some(gateway_core::account::AccountWeight::DEFAULT),
                group_ids: Some(Vec::new()),
            },
        )
        .await
        .expect("batch update accounts");

    assert_eq!(result.config_revision, revision(2));
    assert_eq!(result.account_ids.len(), 2);
    assert_eq!(store.audit_requests(), ["batch-update-request"]);
    assert_eq!(
        recorded(&events),
        [
            "store.builtin_account_identities",
            "store.batch_update_accounts",
            "provider.account_unavailable",
            "provider.account_facts_changed",
            "provider.account_unavailable",
            "provider.account_facts_changed",
            "snapshot.publish_committed",
        ]
    );
}

#[tokio::test]
async fn accounts_batch_update_checks_all_selected_accounts_before_committing() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    let mut accounts = (0..1_000)
        .map(|index| {
            let mut account = account_record("openai");
            account.id = format!("acct_{index}");
            account
        })
        .collect::<Vec<_>>();
    let command = BatchUpdateAccounts {
        account_ids: accounts.iter().map(|account| account.id.clone()).collect(),
        quota_settings: None,
        auto_use_quota_credits: None,
        enabled: None,
        concurrency_limit: Some(None),
        rpm_limit: None,
        weight: None,
        group_ids: None,
        model_access: None,
        outbound_proxy: None,
    };
    accounts.pop();
    store.set_accounts(accounts);
    let services = accounts_service(provider, store.clone()).await;
    let error = services
        .accounts()
        .batch_update(&context("missing-account"), command)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::NotFound);
    assert!(store.audit_requests().is_empty());
    assert_eq!(recorded(&events).len(), 1);
}

fn account_list_query(page_size: u16) -> AccountListQuery {
    AccountListQuery {
        page: 1,
        page_size: gateway_admin::model::PageSize::new(page_size).expect("page size"),
        provider_kind: None,
        group_filter: None,
        search: None,
        status: None,
        sort: Vec::new(),
    }
}

#[tokio::test]
async fn accounts_list_should_return_complete_directory_semantics() {
    let reads = events();
    let provider = FakeProviderAdmin::new("openai", events());
    let capabilities = gateway_admin::model::accounts::ProviderAccountCapabilities {
        quota: true,
        quota_forecast: true,
        profile: true,
        ..Default::default()
    };
    *provider.capabilities.lock().unwrap() = capabilities;
    let mut stored = account_record("openai");
    stored.plan_type = Some("  self_serve_business_prolite  ".to_owned());
    let store = FakeAccountStore::with_account(stored, reads.clone());
    let services = accounts_service(provider, store).await;
    let page = services
        .accounts()
        .list(account_list_query(20))
        .await
        .expect("complete account directory");

    assert_eq!(page.summary.total, 1);
    assert_eq!(page.summary.normal, 1);
    let account = page.items.first().expect("account item");
    assert_eq!(account.capabilities, capabilities);
    assert_eq!(account.account.provider_kind.as_str(), "openai");
    assert_eq!(
        account.projection.status,
        gateway_admin::model::accounts::AccountStatus::Normal
    );
    assert_eq!(
        (
            account.account.plan_type.as_deref(),
            account.plan_type_display.as_deref(),
        ),
        (
            Some("  self_serve_business_prolite  "),
            Some("openai display: self_serve_business_prolite"),
        )
    );

    let (detail, configuration) = services
        .accounts()
        .detail(&ProviderAccountId::new("acct_test").expect("account ID"))
        .await
        .expect("account detail");
    assert_eq!(&detail, account);
    assert_eq!(configuration, Some(document()));
    assert_eq!(
        recorded(&reads),
        ["store.list_accounts", "store.load_account"]
    );
}

#[tokio::test]
async fn accounts_should_fill_missing_plan_from_quota_without_overriding_known_subtypes() {
    for (stored_plan, quota_plan, expected, expected_display) in [
        (None, Some("free"), Some("free"), Some("Plan from quota")),
        (
            Some("  "),
            Some("free"),
            Some("free"),
            Some("Plan from quota"),
        ),
        (
            Some("unknown"),
            Some("free"),
            Some("free"),
            Some("Plan from quota"),
        ),
        (
            Some("self_serve_business_prolite"),
            Some("team"),
            Some("self_serve_business_prolite"),
            Some("openai display: self_serve_business_prolite"),
        ),
        (Some("prolite"), None, Some("prolite"), Some("ProLite")),
        (Some("pro"), None, Some("pro"), Some("Pro")),
        (Some("promax"), None, Some("promax"), Some("ProMax")),
        (None, None, None, None),
    ] {
        let provider = FakeProviderAdmin::new("openai", events());
        provider.set_quota(ProviderQuota {
            upstream: None,
            plan_type: quota_plan.map(str::to_owned),
            plan_type_display: quota_plan.map(|_| "Plan from quota".to_owned()),
            ..empty_quota()
        });
        let mut stored = account_record("openai");
        stored.plan_type = stored_plan.map(str::to_owned);
        let store = FakeAccountStore::with_account(stored, events());
        let services = accounts_service(provider, store).await;
        let page = services
            .accounts()
            .list(account_list_query(20))
            .await
            .expect("account list");
        let account = page.items.first().expect("account item");
        assert_eq!(account.account.plan_type.as_deref(), expected);
        assert_eq!(account.plan_type_display.as_deref(), expected_display);
        for refresh in [false, true] {
            let detail = services
                .accounts()
                .quota(
                    &ProviderAccountId::new("acct_test").expect("account ID"),
                    refresh,
                )
                .await
                .expect("account quota detail");
            assert_eq!(detail.account.plan_type.as_deref(), expected);
            assert_eq!(detail.plan_type_display, account.plan_type_display);
        }
    }
}

#[tokio::test]
async fn accounts_list_should_degrade_quota_failure_to_empty_window_without_dropping_page() {
    let events = events();
    let openai = FakeProviderAdmin::new("openai", events.clone());
    openai.set_quota(ProviderQuota {
        shift_usage: None,
        paused_windows: Vec::new(),
        upstream: None,
        credits: None,
        plan_type: None,
        plan_type_display: None,
        observed_at: Some(Utc::now()),
        refresh_token_expires_at: None,
        windows: vec![ProviderQuotaWindow {
            upstream: None,
            key: "primary".to_owned(),
            group: "shortTerm".to_owned(),
            label: "5小时限额".to_owned(),
            limit_id: None,
            limit_name: None,
            role: None,
            local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
            window_seconds: Some(5 * 60 * 60),
            used_percent: Some(97.0),
            reset_at: Some(Utc::now() + TimeDelta::hours(1)),
            limit_reached: false,
            local_usage: None,
            provider_data: None,
        }],
        weekly_recovery_pending: false,
        limit_reached: false,
        provider_data: None,
    });
    let failing = FakeProviderAdmin::new("xai", events.clone());
    let mut xai_quota = failing.quota.lock().expect("provider quota").clone();
    xai_quota.observed_at = Some(Utc::now());
    failing.set_quota(xai_quota);
    failing.fail_next_quota(ProviderAdminErrorKind::Invalid);
    let store = FakeAccountStore::new("openai", events.clone());
    let mut xai_account = account_record("xai");
    xai_account.id = "acct_bad_xai".to_owned();
    let mut healthy_xai = xai_account.clone();
    healthy_xai.id = "acct_healthy_xai".to_owned();
    let mut second_openai = account_record("openai");
    second_openai.id = "acct_second_openai".to_owned();
    let daily = quota_local_usage("acct_bad_xai", 91);
    *store.rolling_usage.lock().unwrap() = vec![daily.clone()];
    store.set_accounts(vec![
        account_record("openai"),
        xai_account,
        second_openai,
        healthy_xai,
    ]);
    let services = super::AdminHarness::new()
        .accounts(store.clone())
        .settings(Arc::new(StaticSettingsStore::default()))
        .provider(openai.clone())
        .provider(failing.clone())
        .probe(Arc::new(SuccessfulAccountProbe))
        .build()
        .await;

    let page = services
        .accounts()
        .list(account_list_query(4))
        .await
        .expect("one failing quota must not fail the directory page");

    assert_eq!(
        recorded(&events),
        [
            "store.list_accounts",
            "provider.read_quotas",
            "provider.read_quotas"
        ]
    );
    assert!(openai.quota_requests().is_empty());
    assert!(failing.quota_requests().is_empty());
    let queries = store.usage_queries.lock().unwrap();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].1, ["acct_bad_xai", "acct_healthy_xai"]);
    assert_eq!(queries[1].1, ["acct_test", "acct_second_openai"]);
    assert_eq!(queries[0].0, queries[1].0);
    assert_eq!(store.quota_window_queries().len(), 2);
    assert_eq!(
        page.items
            .iter()
            .map(|item| item.account.id.as_str())
            .collect::<Vec<_>>(),
        [
            "acct_test",
            "acct_bad_xai",
            "acct_second_openai",
            "acct_healthy_xai"
        ]
    );
    let by_id = page
        .items
        .iter()
        .map(|item| (item.account.id.as_str(), item))
        .collect::<std::collections::HashMap<_, _>>();
    let healthy = by_id.get("acct_test").expect("healthy account item");
    assert_eq!(healthy.quota.windows.len(), 1);
    assert_eq!(healthy.quota.windows[0].key, "primary");
    let degraded = by_id.get("acct_bad_xai").expect("degraded account item");
    assert_eq!(degraded.usage.as_ref(), Some(&daily));
    assert!(degraded.quota.windows.is_empty());
    assert!(degraded.quota.observed_at.is_none());
    assert!(degraded.quota.provider_data.is_none());
    assert!(by_id["acct_healthy_xai"].quota.observed_at.is_some());
    assert_eq!(by_id["acct_second_openai"].quota.windows.len(), 1);
    assert_eq!(page.summary.total, 4);
}

#[tokio::test]
async fn accounts_list_reports_credential_errors_even_when_quota_is_exhausted() {
    let mut expired = account_record("openai");
    expired.quota = QuotaState::exhausted(
        QuotaEvidence::ProviderDenied,
        std::time::SystemTime::now(),
        None,
    );
    expired.access_token_expires_at = Some(Utc::now() - TimeDelta::minutes(5));
    let mut unknown = account_record("openai");
    unknown.credential_state = CredentialState::Unknown;

    for (case, account) in [
        ("expired with exhausted quota", expired),
        ("unknown", unknown),
    ] {
        let provider = FakeProviderAdmin::new("openai", events());
        let store = FakeAccountStore::with_account(account, events());
        let page = accounts_service(provider, store)
            .await
            .accounts()
            .list(account_list_query(20))
            .await
            .expect("account directory");
        assert_eq!(
            page.items.first().expect("account item").projection.status,
            gateway_admin::model::accounts::AccountStatus::Error,
            "{case}",
        );
    }
}

#[tokio::test]
async fn accounts_list_keeps_normal_status_when_only_the_display_quota_is_exhausted() {
    let provider = FakeProviderAdmin::new("openai", events());
    provider.set_quota(ProviderQuota {
        observed_at: Some(Utc::now()),
        windows: vec![ProviderQuotaWindow {
            upstream: None,
            key: "primary".to_owned(),
            group: "shortTerm".to_owned(),
            label: "5小时限额".to_owned(),
            limit_id: None,
            limit_name: None,
            role: None,
            local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
            window_seconds: Some(5 * 60 * 60),
            used_percent: Some(100.0),
            reset_at: Some(Utc::now() + TimeDelta::hours(1)),
            limit_reached: true,
            local_usage: None,
            provider_data: None,
        }],
        limit_reached: true,
        ..empty_quota()
    });
    let store = FakeAccountStore::new("openai", events());

    let page = accounts_service(provider, store)
        .await
        .accounts()
        .list(account_list_query(20))
        .await
        .expect("account directory with display quota limit");

    let item = page.items.first().expect("account item");
    assert!(item.quota.limit_reached);
    assert_eq!(
        item.projection.status,
        gateway_admin::model::accounts::AccountStatus::Normal,
    );
}

#[tokio::test]
async fn quota_forecast_and_refresh_require_their_own_account_capability() {
    let provider = FakeProviderAdmin::new("example", events());
    let store = FakeAccountStore::new("example", events());
    let services = accounts_service(provider.clone(), store.clone()).await;
    let id = ProviderAccountId::new("acct_test").unwrap();
    provider.capabilities.lock().unwrap().quota_forecast = false;
    let error = services.accounts().quota_forecast(&id).await.unwrap_err();
    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Invalid);
    assert_eq!(
        error.problem().type_uri,
        "/problems/account/quota-forecast-unsupported"
    );
    assert!(provider.quota_requests.lock().unwrap().is_empty());
    assert!(store.quota_window_queries().is_empty());

    *provider.capabilities.lock().unwrap() =
        gateway_admin::model::accounts::ProviderAccountCapabilities {
            quota: true,
            quota_forecast: true,
            ..Default::default()
        };
    let error = services.accounts().quota(&id, true).await.unwrap_err();
    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Invalid);
    assert_eq!(
        error.problem().type_uri,
        "/problems/account/quota-refresh-unsupported"
    );
    assert!(provider.quota_requests.lock().unwrap().is_empty());
    services.accounts().quota_forecast(&id).await.unwrap();
    let requests = provider.quota_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].refresh);
}

#[tokio::test]
async fn quota_forecast_reads_raw_snapshot_and_limits_usage_to_observation_time() {
    let provider = FakeProviderAdmin::new("openai", events());
    let now = Utc::now();
    let observed = now - TimeDelta::hours(1);
    let reset = now + TimeDelta::days(1);
    provider.set_quota(ProviderQuota {
        upstream: None,
        credits: None,
        observed_at: Some(observed),
        limit_reached: true,
        windows: vec![ProviderQuotaWindow {
            upstream: None,
            key: "week".to_owned(),
            group: "shortTerm".to_owned(),
            label: "周额度".to_owned(),
            limit_id: None,
            limit_name: None,
            role: None,
            local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
            window_seconds: Some(7 * 86_400),
            used_percent: Some(20.0),
            reset_at: Some(reset),
            limit_reached: true,
            // Provider 自带的统计不保证与快照同一时间，预测必须重新采样
            local_usage: Some(quota_local_usage("acct_test", 999_999)),
            provider_data: None,
        }],
        ..empty_quota()
    });
    let mut account = account_record("openai");
    account.created_at = now - TimeDelta::days(60);
    let store = FakeAccountStore::with_account(account, events());
    store.set_quota_window_usage(vec![AccountUsageWindowResult {
        account_id: "acct_test".to_owned(),
        key: "week".to_owned(),
        usage: quota_local_usage("acct_test", 1_000),
    }]);
    store.quota_forecast_history.lock().unwrap().usage = QuotaForecastUsage {
        request_count: 10,
        tokens: 1_000,
        known_cost_count: 10,
        ..Default::default()
    };
    let report = accounts_service(provider.clone(), store.clone())
        .await
        .accounts()
        .quota_forecast(&ProviderAccountId::new("acct_test").unwrap())
        .await
        .expect("quota forecast");
    assert_eq!(report.account_id, "acct_test");
    assert_eq!(report.forecasts[0].estimated_tokens, Some(5_000));
    assert_eq!(
        report.forecasts[0].source.as_ref().unwrap().observed_at,
        Some(observed)
    );
    assert_eq!(
        report.forecasts[1].source.as_ref().unwrap().label,
        report.forecasts[0].source.as_ref().unwrap().label,
        "缺少月窗口时两个展示周期复用同一周窗口"
    );
    let queries = store.quota_window_queries();
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].range.start, reset - TimeDelta::days(7));
    assert_eq!(queries[0].range.end, observed);
    let requests = provider.quota_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].refresh);
    assert!(requests[0].rolling_usage.is_none());
}

#[tokio::test]
async fn quota_forecast_does_not_query_usage_without_a_current_snapshot() {
    let provider = FakeProviderAdmin::new("openai", events());
    let store = FakeAccountStore::new("openai", events());
    let report = accounts_service(provider.clone(), store.clone())
        .await
        .accounts()
        .quota_forecast(&ProviderAccountId::new("acct_test").unwrap())
        .await
        .expect("empty forecast");
    assert!(
        report
            .forecasts
            .iter()
            .all(|item| item.estimated_tokens.is_none())
    );
    assert!(store.quota_window_queries().is_empty());
    assert!(!provider.quota_requests.lock().unwrap()[0].refresh);
}

#[tokio::test]
async fn quota_forecast_only_queries_the_two_selected_source_windows() {
    let provider = FakeProviderAdmin::new("openai", events());
    let now = Utc::now();
    let observed = now - TimeDelta::minutes(1);
    let reset = now + TimeDelta::days(1);
    let windows = (0..64)
        .map(|index| {
            let monthly = index % 2 == 1;
            ProviderQuotaWindow {
                upstream: None,
                key: if monthly {
                    format!("month-{index}")
                } else {
                    format!("week-{index}")
                },
                group: if monthly { "monthly" } else { "shortTerm" }.to_owned(),
                label: format!("window-{index}"),
                limit_id: None,
                limit_name: None,
                role: None,
                local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
                window_seconds: Some(if monthly { 30 } else { 7 } * 86_400),
                used_percent: Some(20.0),
                reset_at: Some(reset),
                limit_reached: false,
                local_usage: None,
                provider_data: None,
            }
        })
        .collect();
    provider.set_quota(ProviderQuota {
        upstream: None,
        plan_type: Some("pro".to_owned()),
        observed_at: Some(observed),
        windows,
        ..empty_quota()
    });
    let mut account = account_record("openai");
    account.created_at = now - TimeDelta::days(60);
    let store = FakeAccountStore::with_account(account, events());
    let report = accounts_service(provider, store.clone())
        .await
        .accounts()
        .quota_forecast(&ProviderAccountId::new("acct_test").unwrap())
        .await
        .expect("quota forecast");

    let queries = store.quota_window_queries();
    assert_eq!(
        queries
            .iter()
            .map(|query| query.key.as_str())
            .collect::<Vec<_>>(),
        ["week-0", "month-1"]
    );
    assert_eq!(
        report.forecasts[0].source.as_ref().unwrap().label,
        "window-0"
    );
    assert_eq!(
        report.forecasts[1].source.as_ref().unwrap().label,
        "window-1"
    );
}

#[tokio::test]
async fn quota_forecast_same_window_reversal_keeps_recorded_usage_in_the_report() {
    use gateway_admin::model::quota_forecast::QuotaForecastHistoryPoint;

    for (percents, tokens, expected_tokens, expected_usd) in [
        ([32.0, 30.0, 35.0], [100, 120, 140], 400, 0.4),
        (
            [100.0, 99.0, 99.5],
            [10_000, 10_010, 10_020],
            10_070,
            10.02 / 0.995,
        ),
    ] {
        let now = Utc::now();
        let observed = now - TimeDelta::minutes(1);
        let reset = now + TimeDelta::days(1);
        let provider = FakeProviderAdmin::new("openai", events());
        provider.set_quota(ProviderQuota {
            upstream: None,
            plan_type: Some("pro".to_owned()),
            observed_at: Some(observed),
            windows: vec![ProviderQuotaWindow {
                upstream: None,
                key: "week".to_owned(),
                group: "shortTerm".to_owned(),
                label: "周额度".to_owned(),
                limit_id: None,
                limit_name: None,
                role: None,
                local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
                window_seconds: Some(604_800),
                used_percent: Some(percents[2]),
                reset_at: Some(reset),
                limit_reached: false,
                local_usage: None,
                provider_data: None,
            }],
            ..empty_quota()
        });
        let mut account = account_record("openai");
        account.created_at = now - TimeDelta::days(7);
        let store = FakeAccountStore::with_account(account, events());
        let usage = |requests, tokens| QuotaForecastUsage {
            request_count: requests,
            tokens,
            input_tokens: tokens,
            known_cost_count: requests,
            usd: tokens as f64 / 1_000.0,
            ..Default::default()
        };
        *store.quota_forecast_history.lock().unwrap() = QuotaForecastHistory {
            points: [(3, percents[0], tokens[0]), (2, percents[1], tokens[1])]
                .into_iter()
                .enumerate()
                .map(
                    |(index, (minutes, percent, tokens))| QuotaForecastHistoryPoint {
                        started_at: now - TimeDelta::minutes(5),
                        completed_at: now - TimeDelta::minutes(minutes),
                        usage: usage(index as u64 + 1, tokens),
                        provider_observation: ProviderDocument::new(OpaqueProviderData::new(
                            serde_json::json!({
                                "percent": percent,
                                "reset": (reset + TimeDelta::seconds(17 * index as i64)).to_rfc3339(),
                                "plan": "pro",
                            })
                            .as_object()
                            .unwrap()
                            .clone(),
                        )),
                    },
                )
                .collect(),
            usage: usage(3, tokens[2]),
            pending_request_count: 0,
        };
        let services = accounts_service(provider, store).await;
        let result = services
            .accounts()
            .quota_forecast(&ProviderAccountId::new("acct_test").unwrap())
            .await
            .unwrap();
        let forecast = &result.forecasts[0];
        let source = forecast.source.as_ref().unwrap();
        assert_eq!(source.tokens, Some(tokens[2]));
        assert!((source.usd.unwrap() - tokens[2] as f64 / 1_000.0).abs() < 1e-10);
        assert_eq!(forecast.estimated_tokens, Some(expected_tokens));
        assert!((forecast.estimated_usd.unwrap() - expected_usd).abs() < 1e-10);
        assert!(forecast.unavailable_reason.is_none());
    }
}

#[tokio::test]
async fn quota_forecast_keeps_cycle_totals_through_reset_jitter_and_restarts_after_a_reset() {
    use gateway_admin::model::quota_forecast::QuotaForecastHistoryPoint;
    let now = Utc::now();
    let observed = now - TimeDelta::minutes(1);
    let reset = now + TimeDelta::days(1);
    let added = now - TimeDelta::hours(5);
    let provider = FakeProviderAdmin::new("openai", events());
    let mut quota = ProviderQuota {
        upstream: None,
        credits: None,
        plan_type: Some("pro".to_owned()),
        observed_at: Some(observed),
        windows: vec![ProviderQuotaWindow {
            upstream: None,
            key: "week".to_owned(),
            group: "shortTerm".to_owned(),
            label: "周额度".to_owned(),
            limit_id: None,
            limit_name: None,
            role: None,
            local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
            window_seconds: Some(604_800),
            used_percent: Some(65.0),
            reset_at: Some(reset),
            limit_reached: false,
            local_usage: None,
            provider_data: None,
        }],
        ..empty_quota()
    };
    let mut account = account_record("openai");
    account.created_at = added;
    let store = FakeAccountStore::with_account(account, events());
    let usage = |tokens| QuotaForecastUsage {
        request_count: tokens / 100,
        tokens,
        known_cost_count: tokens / 100,
        usd: tokens as f64 / 100.0,
        ..Default::default()
    };
    let point_with_plan = |hours, percent, tokens, delta, plan: Option<&str>| {
        let observation = serde_json::json!({
            "percent": percent,
            "reset": (reset + TimeDelta::seconds(delta)).to_rfc3339(),
            "plan": plan,
        });
        QuotaForecastHistoryPoint {
            started_at: now - TimeDelta::hours(hours) - TimeDelta::seconds(10),
            completed_at: now - TimeDelta::hours(hours),
            usage: usage(tokens),
            provider_observation: ProviderDocument::new(OpaqueProviderData::new(
                observation.as_object().unwrap().clone(),
            )),
        }
    };
    let make_point =
        |hours, percent, tokens, delta| point_with_plan(hours, percent, tokens, delta, Some("pro"));
    *store.quota_forecast_history.lock().unwrap() = QuotaForecastHistory {
        points: vec![
            make_point(4, 20.0, 20_000, 0),
            make_point(3, 58.0, 62_000, 17),
            make_point(2, 58.0, 62_500, 0),
        ],
        usage: usage(70_600),
        pending_request_count: 1,
    };
    let services = accounts_service(provider.clone(), store.clone()).await;
    let account_id = ProviderAccountId::new("acct_test").unwrap();
    let read_report = async || {
        services
            .accounts()
            .quota_forecast(&account_id)
            .await
            .unwrap()
    };
    for offset in [0, 3, 6, 7, 17, -23] {
        quota.windows[0].reset_at = Some(reset + TimeDelta::seconds(offset));
        provider.set_quota(quota.clone());
        let report = read_report().await;
        let week = &report.forecasts[0];
        let source = week.source.as_ref().unwrap();
        assert_eq!(source.tokens, Some(70_600));
        assert_eq!(source.usd, Some(706.0));
        assert_eq!(week.estimated_tokens, Some(109_956));
        assert!((week.estimated_usd.unwrap() - (706.0 + 506.0 * 35.0 / 45.0)).abs() < 1e-9);
        assert!(week.unavailable_reason.is_none());
    }
    assert_eq!(store.quota_window_queries()[0].range.start, added);
    store
        .quota_forecast_history
        .lock()
        .unwrap()
        .points
        .push(make_point(1, 62.0, 66_000, 3_600));
    let result = read_report().await;
    assert_eq!(
        result.forecasts[0].source.as_ref().unwrap().tokens,
        Some(70_600)
    );
    assert!(result.forecasts[0].estimated_tokens.is_some());
    // 两份旧读数的截止时刻均已过去，新请求开始于旧窗口结束后
    quota.windows[0].used_percent = Some(40.0);
    provider.set_quota(quota.clone());
    *store.quota_forecast_history.lock().unwrap() = QuotaForecastHistory {
        points: vec![
            make_point(4, 75.0, 1_000, -90_000),
            make_point(2, 85.0, 1_500, -90_021),
        ],
        usage: usage(2_000),
        ..Default::default()
    };
    let waiting = read_report().await;
    assert_eq!(
        waiting.forecasts[0].source.as_ref().unwrap().tokens,
        Some(2_000)
    );
    assert!(waiting.forecasts[0].estimated_tokens.is_none());
    let mut first = make_point(1, 5.0, 1_750, 0);
    first.completed_at = now - TimeDelta::minutes(45);
    first.started_at = first.completed_at - TimeDelta::seconds(10);
    let mut next = make_point(1, 20.0, 1_900, 0);
    next.completed_at = now - TimeDelta::minutes(20);
    next.started_at = next.completed_at - TimeDelta::seconds(10);
    store
        .quota_forecast_history
        .lock()
        .unwrap()
        .points
        .extend([first, next]);
    let result = read_report().await;
    let cycle = &result.forecasts[0];
    assert!(cycle.unavailable_reason.is_none());
    assert_eq!(cycle.source.as_ref().unwrap().tokens, Some(250));
    assert_eq!(cycle.estimated_tokens, Some(679));

    for (plan, expected_tokens) in [(None, 2_000), (Some("plus"), 500)] {
        store.quota_forecast_history.lock().unwrap().points = vec![
            make_point(4, 20.0, 1_000, 0),
            point_with_plan(3, 25.0, 1_200, 0, plan),
            make_point(2, 30.0, 1_500, 0),
        ];
        let report = read_report().await;
        assert_eq!(
            report.forecasts[0].source.as_ref().unwrap().tokens,
            Some(expected_tokens)
        );
    }

    // 上游提前给出新的七天窗口时，直接从新起点查询，首条配对样本前的用量也留在累计中
    let new_start = now - TimeDelta::hours(1);
    quota.windows[0].reset_at = Some(new_start + TimeDelta::days(7));
    provider.set_quota(quota);
    *store.quota_forecast_history.lock().unwrap() = QuotaForecastHistory {
        usage: usage(400),
        ..Default::default()
    };
    let report = read_report().await;
    assert_eq!(
        store.quota_window_queries().last().unwrap().range.start,
        new_start
    );
    assert_eq!(
        report.forecasts[0].source.as_ref().unwrap().tokens,
        Some(400)
    );
}

#[tokio::test]
async fn peer_account_usage_should_follow_budget_windows_without_borrowing_pool_windows() {
    use gateway_admin::model::upstream_info::{
        ProviderUpstreamInfo, UpstreamQuotaAmount, UpstreamQuotaWindow,
    };

    for (longest, period) in [
        (86_400, AccountUsagePeriod::Daily),
        (604_800, AccountUsagePeriod::Weekly),
        (14 * 86_400, AccountUsagePeriod::Quota),
    ] {
        let provider = FakeProviderAdmin::new("openai", events());
        let mut account = account_record("openai");
        account.concurrency_limit = None;
        account.authentication_kind = "api_key".to_owned();
        account.created_at = Utc::now() - TimeDelta::days(60);
        let store = FakeAccountStore::with_account(account, events());
        let reset_at = Utc::now() + TimeDelta::hours(1);
        let mut quota = empty_quota();
        quota.upstream = Some(ProviderUpstreamInfo {
            max_concurrency: Some(7),
            requests_per_minute: Some(60),
            discovered: true,
            observed_at: Some(Utc::now()),
            stale: false,
            connection_revision: "1".to_owned(),
            last_error: None,
            pool: None,
        });
        quota.windows = [86_400, 604_800, 14 * 86_400, 30 * 86_400]
            .into_iter()
            .filter(|seconds| *seconds <= longest || *seconds == 30 * 86_400)
            .map(|seconds| ProviderQuotaWindow {
                upstream: Some(UpstreamQuotaWindow {
                    account_id: None,
                    observed_at: Some(Utc::now()),
                    stale: false,
                    amount: (seconds <= longest).then(|| UpstreamQuotaAmount {
                        unit: "USD".to_owned(),
                        used: "1".to_owned(),
                        remaining: Some("9".to_owned()),
                        total: Some("10".to_owned()),
                    }),
                }),
                key: seconds.to_string(),
                group: "general".to_owned(),
                label: "额度".to_owned(),
                limit_id: None,
                limit_name: None,
                role: None,
                local_usage_attribution: if seconds <= longest {
                    QuotaLocalUsageAttribution::AccountWide
                } else {
                    QuotaLocalUsageAttribution::Unavailable
                },
                window_seconds: Some(seconds),
                used_percent: Some(10.0),
                reset_at: Some(reset_at),
                limit_reached: false,
                local_usage: None,
                provider_data: None,
            })
            .collect();
        provider.set_quota(quota.clone());
        let window_usage = [86_400, 604_800, 14 * 86_400]
            .into_iter()
            .filter(|seconds| *seconds <= longest)
            .map(|seconds| AccountUsageWindowResult {
                account_id: "acct_test".to_owned(),
                key: seconds.to_string(),
                usage: quota_local_usage("acct_test", if seconds == longest { 1_234 } else { 123 }),
            })
            .collect::<Vec<_>>();
        store.set_quota_window_usage(window_usage.clone());
        let services = accounts_service(provider.clone(), store.clone()).await;
        let page = services
            .accounts()
            .list(account_list_query(20))
            .await
            .unwrap();
        assert_eq!(
            page.items[0].usage.as_ref().unwrap().total_tokens,
            Some(1_234)
        );
        assert_eq!(page.items[0].usage_period, period);
        assert_eq!(page.items[0].capacity.total_slots, Some(7));
        assert_eq!(page.items[0].account.concurrency_limit, None);
        let queries = store.quota_window_queries();
        assert_eq!(queries.len(), window_usage.len());
        for (query, expected) in queries.iter().zip(&window_usage) {
            assert_eq!(query.key, expected.key);
            assert_eq!(
                query.range.start,
                reset_at - TimeDelta::seconds(query.key.parse().unwrap())
            );
            assert_eq!(query.range.end, reset_at);
            let window = page.items[0]
                .quota
                .windows
                .iter()
                .find(|window| window.key == query.key)
                .unwrap();
            assert_eq!(window.local_usage.as_ref(), Some(&expected.usage));
            assert_eq!(window.used_percent, Some(10.0));
            assert_eq!(
                window
                    .upstream
                    .as_ref()
                    .unwrap()
                    .amount
                    .as_ref()
                    .unwrap()
                    .used,
                "1"
            );
        }
        assert!(
            page.items[0]
                .quota
                .windows
                .last()
                .unwrap()
                .local_usage
                .is_none()
        );
        let id = ProviderAccountId::new("acct_test").unwrap();
        let detail = services.accounts().quota(&id, false).await.unwrap();
        assert_eq!(detail.usage_period, period);
        assert_eq!(detail.usage, page.items[0].usage);
        assert_eq!(detail.quota.windows, page.items[0].quota.windows);
        assert_eq!(store.quota_window_queries()[0].range, queries[0].range);

        quota
            .windows
            .iter_mut()
            .find(|window| window.window_seconds == Some(longest))
            .unwrap()
            .reset_at = None;
        provider.set_quota(quota);
        store.set_quota_window_usage(
            window_usage
                .into_iter()
                .filter(|usage| usage.key != longest.to_string())
                .collect(),
        );
        let unopened = services.accounts().quota(&id, false).await.unwrap();
        assert_eq!(unopened.usage_period, period);
        assert!(
            unopened.usage.is_none(),
            "未开启的最长窗口不能借用日窗口或历史累计"
        );
    }
}

#[tokio::test]
async fn api_key_list_and_detail_accumulate_usage_since_creation() {
    let provider = FakeProviderAdmin::new("openai", events());
    let mut account = account_record("openai");
    account.authentication_kind = "api_key".to_owned();
    account.created_at = Utc::now() - TimeDelta::days(60);
    let added_at = account.created_at;
    let store = FakeAccountStore::with_account(account, events());
    *store.rolling_usage.lock().unwrap() = vec![quota_local_usage("acct_test", 17)];
    store.set_quota_window_usage(vec![AccountUsageWindowResult {
        account_id: "acct_test".to_owned(),
        key: "account-lifetime".to_owned(),
        usage: quota_local_usage("acct_test", 4_330_000),
    }]);
    let services = accounts_service(provider, store.clone()).await;
    let page = services
        .accounts()
        .list(account_list_query(20))
        .await
        .unwrap();
    assert!(page.items[0].quota.windows.is_empty());
    assert_eq!(page.items[0].usage_period, AccountUsagePeriod::General);
    assert_eq!(
        page.items[0].usage.as_ref().unwrap().total_tokens,
        Some(4_330_000)
    );
    let queries = store.quota_window_queries();
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].range.start, added_at);
    assert!(queries[0].range.end > added_at + TimeDelta::days(59));
    let detail = services
        .accounts()
        .quota(&ProviderAccountId::new("acct_test").unwrap(), false)
        .await
        .unwrap();
    assert_eq!(detail.usage, page.items[0].usage);
    assert_eq!(detail.usage_period, AccountUsagePeriod::General);
    assert!(detail.quota.windows.is_empty());
    assert_eq!(store.quota_window_queries()[0].range.start, added_at);
    assert!(store.usage_queries.lock().unwrap().is_empty());
}

fn gemini_weekly_window() -> ProviderQuotaWindow {
    ProviderQuotaWindow {
        upstream: None,
        key: "gemini-weekly".to_owned(),
        group: "shortTerm".to_owned(),
        label: "周额度".to_owned(),
        limit_id: Some("gemini".to_owned()),
        limit_name: Some("Gemini Models".to_owned()),
        role: None,
        local_usage_attribution: QuotaLocalUsageAttribution::Unavailable,
        window_seconds: Some(604_800),
        used_percent: Some(25.0),
        reset_at: Some(Utc::now() + TimeDelta::days(6)),
        limit_reached: false,
        local_usage: None,
        provider_data: None,
    }
}

#[tokio::test]
async fn group_warmup_rejects_cross_group_models_before_committing() {
    use gateway_admin::model::provider_credentials::QuotaModelGroup;
    let provider = FakeProviderAdmin::new("antigravity", events());
    provider
        .capabilities
        .lock()
        .unwrap()
        .quota_settings_supported = true;
    let store = FakeAccountStore::new("antigravity", events());
    let services = accounts_service(provider.clone(), store.clone()).await;
    let command = |model: &str| BatchUpdateAccounts {
        account_ids: vec!["acct_test".into()],
        quota_settings: Some(
            serde_json::from_value(serde_json::json!({
                "gemini-weekly": {"limitPercent": 90, "warmup":{"model": model}}
            }))
            .unwrap(),
        ),
        auto_use_quota_credits: None,
        enabled: None,
        concurrency_limit: None,
        rpm_limit: None,
        weight: None,
        group_ids: None,
        model_access: None,
        outbound_proxy: None,
    };
    let mut window = gemini_weekly_window();
    provider.set_quota(ProviderQuota {
        windows: vec![window.clone()],
        ..empty_quota()
    });
    assert!(
        services
            .accounts()
            .batch_update(&context("missing-group"), command("gemini"))
            .await
            .is_err()
    );
    window.local_usage_attribution = QuotaLocalUsageAttribution::Models(QuotaModelGroup {
        ids: ["gemini".to_owned()].into_iter().collect(),
        usage_since: None,
        denied_until: None,
    });
    provider.set_quota(ProviderQuota {
        windows: vec![window],
        ..empty_quota()
    });
    assert!(
        services
            .accounts()
            .batch_update(&context("wrong-model"), command("claude"))
            .await
            .is_err()
    );
    assert!(store.audit_requests().is_empty());
    services
        .accounts()
        .batch_update(&context("same-group"), command("gemini"))
        .await
        .unwrap();
    assert_eq!(store.audit_requests().len(), 1);
}

#[tokio::test]
async fn accounts_list_and_detail_keep_recent_week_usage_separate_from_group_quotas() {
    use gateway_admin::model::provider_credentials::AccountUsageLookback;

    let provider = FakeProviderAdmin::new("antigravity", events());
    *provider.usage_lookback.lock().unwrap() = AccountUsageLookback::RecentWeek;
    let store = FakeAccountStore::new("antigravity", events());
    let expected_usage = quota_local_usage("acct_test", 139);
    let mut daily_account = account_record("xai");
    daily_account.id = "acct_daily".to_owned();
    store.accounts.lock().unwrap().push(daily_account);
    let daily_usage = quota_local_usage("acct_daily", 23);
    *store.rolling_usage.lock().unwrap() = vec![expected_usage.clone(), daily_usage.clone()];
    let services = super::AdminHarness::new()
        .accounts(store.clone())
        .settings(Arc::new(StaticSettingsStore::default()))
        .provider(provider.clone())
        .provider(FakeProviderAdmin::new("xai", events()))
        .build()
        .await;
    let grouped_window = gemini_weekly_window();
    for windows in [Vec::new(), vec![grouped_window]] {
        provider.set_quota(ProviderQuota {
            windows: windows.clone(),
            ..empty_quota()
        });
        let page = services
            .accounts()
            .list(account_list_query(20))
            .await
            .unwrap();
        let detail = services
            .accounts()
            .quota(&ProviderAccountId::new("acct_test").unwrap(), false)
            .await
            .unwrap();
        let refreshed = services
            .accounts()
            .quota(&ProviderAccountId::new("acct_test").unwrap(), true)
            .await
            .unwrap();
        for item in [&page.items[0], &detail, &refreshed] {
            assert_eq!(item.quota.windows, windows);
            assert_eq!(item.usage.as_ref(), Some(&expected_usage));
            assert_eq!(item.usage_period, AccountUsagePeriod::RecentWeek);
        }
        assert!(store.quota_window_queries().is_empty());
        let daily = page
            .items
            .iter()
            .find(|item| item.account.id == "acct_daily")
            .unwrap();
        assert_eq!(daily.usage.as_ref(), Some(&daily_usage));
        assert_eq!(daily.usage_period, AccountUsagePeriod::Daily);
        let queries = std::mem::take(&mut *store.usage_queries.lock().unwrap());
        assert_eq!(queries.len(), 4);
        assert_eq!(queries[0].0.end, queries[1].0.end);
        for (range, ids) in queries {
            if ids == ["acct_daily"] {
                assert_eq!(range.end - range.start, TimeDelta::hours(24));
                continue;
            }
            assert_eq!(ids, ["acct_test"]);
            let timezone = gateway_core::time::DeploymentTimeZone::default();
            assert_eq!(range.start, timezone.days_before(range.end, 6).unwrap());
            assert!(range.end - range.start >= TimeDelta::days(6));
            assert!(range.end - range.start < TimeDelta::days(7));
        }
    }
}

#[tokio::test]
async fn accounts_list_should_attach_local_usage_to_quota_windows() {
    let provider = FakeProviderAdmin::new("openai", events());
    let reset_at = Utc::now() + TimeDelta::hours(1);
    provider.set_quota(ProviderQuota {
        shift_usage: None,
        paused_windows: Vec::new(),
        upstream: None,
        credits: None,
        plan_type: None,
        plan_type_display: None,
        observed_at: Some(Utc::now()),
        refresh_token_expires_at: None,
        windows: vec![ProviderQuotaWindow {
            upstream: None,
            key: "primary".to_owned(),
            group: "shortTerm".to_owned(),
            label: "5小时限额".to_owned(),
            limit_id: None,
            limit_name: None,
            role: None,
            local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
            window_seconds: Some(5 * 60 * 60),
            used_percent: Some(97.0),
            reset_at: Some(reset_at),
            limit_reached: false,
            local_usage: None,
            provider_data: None,
        }],
        weekly_recovery_pending: false,
        limit_reached: false,
        provider_data: None,
    });
    let store = FakeAccountStore::new("openai", events());
    store.set_quota_window_usage(vec![AccountUsageWindowResult {
        account_id: "acct_test".to_owned(),
        key: "primary".to_owned(),
        usage: quota_local_usage("acct_test", 4_330_000),
    }]);

    let page = accounts_service(provider, store.clone())
        .await
        .accounts()
        .list(account_list_query(20))
        .await
        .expect("quota window usage");

    let item = &page.items[0];
    let usage = item.quota.windows[0]
        .local_usage
        .as_ref()
        .expect("quota window local usage");
    assert_eq!(usage.total_tokens, Some(4_330_000));
    // 短期额度条保留自己的本地用量，但不作为周/月统计面板的回退
    assert!(item.usage.is_none());

    let queries = store.quota_window_queries();
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].account_id, "acct_test");
    assert_eq!(queries[0].key, "primary");
    assert_eq!(queries[0].range.start, reset_at - TimeDelta::hours(5));
    assert_eq!(queries[0].range.end, reset_at);
}

#[tokio::test]
async fn accounts_list_and_quota_refresh_should_select_the_same_weekly_or_monthly_usage() {
    let provider = FakeProviderAdmin::new("openai", events());
    let store = FakeAccountStore::new("openai", events());
    let services = accounts_service(provider.clone(), store.clone()).await;
    let account_id = ProviderAccountId::new("acct_test").expect("account id");
    let reset_at = Utc::now() + TimeDelta::days(1);
    let short = ProviderQuotaWindow {
        upstream: None,
        key: "short".to_owned(),
        group: "shortTerm".to_owned(),
        label: "5小时限额".to_owned(),
        limit_id: None,
        limit_name: None,
        role: None,
        local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
        window_seconds: Some(18_000),
        used_percent: Some(50.0),
        reset_at: Some(reset_at),
        limit_reached: false,
        local_usage: None,
        provider_data: None,
    };
    let week = ProviderQuotaWindow {
        upstream: None,
        key: "week".to_owned(),
        label: "周额度".to_owned(),
        window_seconds: Some(7 * 86_400),
        ..short.clone()
    };
    let month = ProviderQuotaWindow {
        upstream: None,
        key: "month".to_owned(),
        group: "monthly".to_owned(),
        label: "月额度".to_owned(),
        window_seconds: Some(30 * 86_400),
        ..short.clone()
    };
    for (windows, selected_key, tokens, duration) in [
        (vec![short.clone(), month.clone(), week], "week", 700, 7),
        (vec![short, month], "month", 3000, 30),
    ] {
        provider.set_quota(ProviderQuota {
            upstream: None,
            windows,
            ..empty_quota()
        });
        store.set_quota_window_usage(
            [("short", 50), ("week", 700), ("month", 3000)]
                .into_iter()
                .map(|(key, total)| AccountUsageWindowResult {
                    account_id: account_id.to_string(),
                    key: key.to_owned(),
                    usage: quota_local_usage(account_id.as_str(), total),
                })
                .collect(),
        );
        let page = services
            .accounts()
            .list(account_list_query(20))
            .await
            .expect("list accounts");
        let refreshed = services
            .accounts()
            .quota(&account_id, true)
            .await
            .expect("refresh quota");
        let expected = quota_local_usage(account_id.as_str(), tokens);
        for item in [&page.items[0], &refreshed] {
            let usage = item.usage.as_ref().expect("selected window usage");
            assert_eq!(usage.total_tokens, expected.total_tokens);
            assert_eq!(
                item.quota
                    .usage_window()
                    .map(|(window, _)| window.key.as_str()),
                Some(selected_key)
            );
        }
        let queries = store.quota_window_queries();
        let selected = queries
            .iter()
            .find(|query| query.key == selected_key)
            .expect("selected query");
        assert_eq!(selected.range.start, reset_at - TimeDelta::days(duration));
        assert_eq!(selected.range.end, reset_at);
        assert!(store.usage_queries.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn account_windows_attach_only_the_usage_allowed_by_the_provider() {
    let provider = FakeProviderAdmin::new("openai", events());
    let reset_at = Utc::now() + TimeDelta::days(7);
    let mut quota = ProviderQuota {
        shift_usage: None,
        paused_windows: Vec::new(),
        upstream: None,
        credits: None,
        plan_type: None,
        plan_type_display: None,
        observed_at: Some(Utc::now()),
        refresh_token_expires_at: None,
        windows: vec![
            ProviderQuotaWindow {
                upstream: None,
                key: "core-primary".to_owned(),
                group: "weekly".to_owned(),
                label: "周额度".to_owned(),
                limit_id: Some("codex".to_owned()),
                limit_name: None,
                role: None,
                local_usage_attribution: QuotaLocalUsageAttribution::AccountWide,
                window_seconds: Some(7 * 24 * 60 * 60),
                used_percent: Some(1.0),
                reset_at: Some(reset_at),
                limit_reached: false,
                local_usage: None,
                provider_data: None,
            },
            ProviderQuotaWindow {
                upstream: None,
                key: "codex-bengalfox-primary".to_owned(),
                group: "weekly".to_owned(),
                label: "周额度".to_owned(),
                limit_id: Some("codex_bengalfox".to_owned()),
                limit_name: Some("GPT-5.3-Codex-Spark".to_owned()),
                role: None,
                local_usage_attribution: QuotaLocalUsageAttribution::Unavailable,
                window_seconds: Some(7 * 24 * 60 * 60),
                used_percent: Some(0.0),
                reset_at: Some(reset_at),
                limit_reached: false,
                local_usage: None,
                provider_data: None,
            },
        ],
        weekly_recovery_pending: false,
        limit_reached: false,
        provider_data: None,
    };
    let ids = std::collections::BTreeSet::from(["model-in-group".to_owned()]);
    let mut grouped = quota.windows[1].clone();
    grouped.key = "known-group".to_owned();
    let since = Utc::now() + TimeDelta::hours(1);
    grouped.local_usage_attribution = QuotaLocalUsageAttribution::Models(
        gateway_admin::model::provider_credentials::QuotaModelGroup {
            ids: ids.clone(),
            usage_since: Some(since),
            denied_until: None,
        },
    );
    let mut expired = grouped.clone();
    expired.key = "expired".to_owned();
    expired.reset_at = Some(Utc::now() - TimeDelta::seconds(1));
    if let QuotaLocalUsageAttribution::Models(group) = &mut expired.local_usage_attribution {
        group.usage_since = None;
    }
    quota.windows.push(expired);
    quota.windows.push(grouped);
    provider.set_quota(quota);
    let store = FakeAccountStore::new("openai", events());
    store.set_quota_window_usage(vec![
        AccountUsageWindowResult {
            account_id: "acct_test".to_owned(),
            key: "core-primary".to_owned(),
            usage: quota_local_usage("acct_test", 12_818_806),
        },
        AccountUsageWindowResult {
            account_id: "acct_test".to_owned(),
            key: "codex-bengalfox-primary".to_owned(),
            usage: quota_local_usage("acct_test", 127_926),
        },
        AccountUsageWindowResult {
            account_id: "acct_test".to_owned(),
            key: "known-group".to_owned(),
            usage: quota_local_usage("acct_test", 85),
        },
    ]);

    let page = accounts_service(provider, store.clone())
        .await
        .accounts()
        .list(account_list_query(20))
        .await
        .expect("quota window usage");

    let local_tokens = page.items[0]
        .quota
        .windows
        .iter()
        .map(|window| {
            (
                window.key.as_str(),
                window
                    .local_usage
                    .as_ref()
                    .and_then(|usage| usage.total_tokens),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        local_tokens,
        [
            ("core-primary", Some(12_818_806)),
            ("codex-bengalfox-primary", None),
            ("expired", None),
            ("known-group", Some(85)),
        ],
    );
    assert_eq!(
        page.items[0]
            .usage
            .as_ref()
            .and_then(|usage| usage.total_tokens),
        Some(12_818_806),
    );
    let queries = store.quota_window_queries();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].models, None);
    assert_eq!(queries[1].models.as_ref(), Some(&ids));
    assert_eq!(queries[1].range.start, since);
    assert_eq!(queries[1].range.end, reset_at);
}

#[tokio::test]
async fn accounts_refresh_provider_failure_should_not_call_store_commit() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    provider.fail_next(ProviderAdminErrorKind::Unavailable);
    let store = FakeAccountStore::new("openai", events.clone());
    let services = accounts_service(provider, store).await;

    services
        .accounts()
        .refresh(
            &context("refresh-provider-error"),
            ProviderAccountId::new("acct_test").expect("account ID"),
        )
        .await
        .expect_err("Provider preparation must fail");

    assert_eq!(
        recorded(&events),
        ["store.load_account", "provider.prepare_refresh"]
    );
}

#[tokio::test]
async fn reset_credit_retries_the_same_command_after_oauth_refresh_with_or_without_quota() {
    for (kind, quota_failure) in [
        ("openai", None),
        ("example", Some(ProviderAdminErrorKind::Unsupported)),
    ] {
        let events = events();
        let provider = FakeProviderAdmin::new(kind, events.clone());
        provider.fail_next(ProviderAdminErrorKind::CredentialRefreshRequired);
        if let Some(failure) = quota_failure {
            provider.fail_next_quota(failure);
        }
        let store = FakeAccountStore::new(kind, events.clone());
        let services = accounts_service(provider.clone(), store).await;
        let command = ConsumeProviderResetCredit {
            account_id: ProviderAccountId::new("acct_test").unwrap(),
            credit_id: Some("credit_1".into()),
            redeem_request_id: uuid::Uuid::parse_str("8fbf302d-11df-4bd5-82e4-08e4b3df7874")
                .unwrap(),
        };

        let result = services
            .accounts()
            .consume_reset_credit(&context("reset-credit-refresh"), command.clone())
            .await
            .expect("consume after OAuth refresh");

        assert_eq!(result.code, "reset", "{kind}");
        assert_eq!(
            provider.reset_credit_commands(),
            [command.clone(), command],
            "{kind}"
        );
        let events = recorded(&events);
        assert!(events.contains(&"provider.prepare_refresh"));
        assert_eq!(
            events
                .iter()
                .filter(|event| **event == "store.commit_refresh")
                .count(),
            1,
            "{kind}"
        );
    }
}

#[tokio::test]
async fn explicit_quota_refresh_rejects_an_unsupported_provider_response() {
    let provider = FakeProviderAdmin::new("example", events());
    provider.fail_next_quota(ProviderAdminErrorKind::Unsupported);
    let services =
        accounts_service(provider.clone(), FakeAccountStore::new("example", events())).await;

    let error = services
        .accounts()
        .quota(&ProviderAccountId::new("acct_test").unwrap(), true)
        .await
        .expect_err("显式刷新不能被解释为空额度投影");

    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Invalid);
    assert!(matches!(provider.quota_requests().as_slice(), [request] if request.refresh));
}

#[tokio::test]
async fn reset_credit_unknown_result_should_keep_a_stable_admin_kind() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    provider.fail_next(ProviderAdminErrorKind::Ambiguous);
    let store = FakeAccountStore::new("openai", events);
    let services = accounts_service(provider, store).await;
    let command = ConsumeProviderResetCredit {
        account_id: ProviderAccountId::new("acct_test").expect("account ID"),
        credit_id: Some("credit_1".to_owned()),
        redeem_request_id: uuid::Uuid::parse_str("244e790c-42a3-4ec9-a45d-a32b218bc8ac")
            .expect("UUID v4"),
    };

    let error = services
        .accounts()
        .consume_reset_credit(&context("reset-credit-ambiguous"), command)
        .await
        .expect_err("ambiguous consume result must remain classified");

    assert_eq!(
        error.kind(),
        gateway_admin::model::AdminErrorKind::UpstreamResultUnknown
    );
    let problem = serde_json::to_value(error.problem()).unwrap();
    assert_eq!(problem["type"], "/problems/common/upstream-result-unknown");
    assert_eq!(problem["outcome"], "unknown");
    assert_eq!(problem["status"], 502);
}

#[tokio::test]
async fn accounts_refresh_should_not_expose_the_provider_failure_message() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let upstream_message = "Your refresh token has already been used.";
    provider.fail_next_with_message(ProviderAdminErrorKind::Conflict, upstream_message);
    let store = FakeAccountStore::new("openai", events.clone());
    let services = accounts_service(provider, store).await;

    let error = services
        .accounts()
        .refresh(
            &context("refresh-provider-message"),
            ProviderAccountId::new("acct_test").expect("account ID"),
        )
        .await
        .expect_err("Provider preparation must fail");

    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Conflict);
    assert_eq!(error.problem().type_uri, "/problems/provider/conflict");
    assert_eq!(error.problem().status, 409);
    assert!(
        !serde_json::to_string(error.problem())
            .unwrap()
            .contains(upstream_message)
    );
    assert!(!error.to_string().contains(upstream_message));
    assert_eq!(
        recorded(&events),
        ["store.load_account", "provider.prepare_refresh"]
    );
}

#[tokio::test]
async fn accounts_refresh_store_failure_should_drop_guard_after_commit_attempt() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    store.fail_next_commit();
    let services = accounts_service(provider, store).await;

    services
        .accounts()
        .refresh(
            &context("refresh-store-error"),
            ProviderAccountId::new("acct_test").expect("account ID"),
        )
        .await
        .expect_err("Store commit must fail");

    assert_eq!(
        recorded(&events),
        [
            "store.load_account",
            "provider.prepare_refresh",
            "store.commit_refresh",
            "guard.drop",
        ]
    );
}

pub(super) fn events() -> EventLog {
    Arc::new(Mutex::new(Vec::new()))
}

pub(super) fn recorded(events: &EventLog) -> Vec<&'static str> {
    events.lock().expect("recorded events").clone()
}

pub(super) fn context(request_id: &str) -> MutationContext {
    MutationContext {
        actor: gateway_admin::model::MutationActor::AdminSession {
            admin_user_id: "admin-test".to_owned(),
        },
        request_id: request_id.to_owned(),
    }
}

pub(super) fn document() -> ProviderDocument {
    ProviderDocument::new(OpaqueProviderData::new(Default::default()))
}

fn empty_quota() -> ProviderQuota {
    ProviderQuota {
        shift_usage: None,
        paused_windows: Vec::new(),
        upstream: None,
        credits: None,
        plan_type: None,
        plan_type_display: None,
        observed_at: None,
        refresh_token_expires_at: None,
        windows: Vec::new(),
        weekly_recovery_pending: false,
        limit_reached: false,
        provider_data: None,
    }
}

fn quota_local_usage(account_id: &str, total_tokens: u64) -> AccountUsage {
    AccountUsage {
        account_id: account_id.to_owned(),
        request_count: 1,
        success_count: 1,
        input_tokens: Some(total_tokens),
        output_tokens: Some(0),
        cached_input_tokens: Some(0),
        cache_write_input_tokens: Some(0),
        reasoning_output_tokens: Some(0),
        image_input_tokens: Some(0),
        image_output_tokens: Some(0),
        image_request_count: 0,
        image_request_failed_count: 0,
        total_tokens: Some(total_tokens),
        cost_coverage: Default::default(),
        costs: Vec::new(),
        last_used_at: Some(Utc::now()),
        request_buckets: Vec::new(),
        models: Vec::new(),
    }
}

pub(super) fn paused_account(kind: &str) -> AccountRecord {
    AccountRecord {
        outbound_proxy_id: Some("proxy_test".to_owned()),
        outbound_proxy_enabled: false,
        outbound_proxy_blocked: true,
        ..account_record(kind)
    }
}

pub(super) fn account_record(kind: &str) -> AccountRecord {
    let now = Utc::now();
    AccountRecord {
        quota_paused: false,
        quota_settings: Default::default(),
        auto_use_quota_credits: false,
        outbound_proxy_id: None,
        outbound_proxy_enabled: true,
        outbound_proxy_blocked: false,
        notes: None,
        model_access: Default::default(),
        outbound_proxy: None,
        id: "acct_test".to_owned(),
        provider_kind: ProviderKind::new(kind).expect("provider kind"),
        groups: Vec::new(),
        name: "test account".to_owned(),
        email: Some("test@example.invalid".to_owned()),
        upstream_user_id: Some("upstream-user".to_owned()),
        upstream_account_id: None,
        plan_type: Some("test".to_owned()),
        authentication_kind: "oauth".to_owned(),
        credential_revision: revision(1),
        has_refresh_token: true,
        access_token_expires_at: Some(now + TimeDelta::hours(1)),
        next_refresh_at: Some(now + TimeDelta::minutes(30)),
        enabled: true,
        concurrency_limit: None,
        rpm_limit: None,
        weight: gateway_core::account::AccountWeight::DEFAULT,
        credential_state: CredentialState::Ready,
        credential_observed_at: now,
        quota: QuotaState::allowed(now.into()),
        last_error_reason: None,
        last_error_message: None,
        created_at: now,
        updated_at: now,
    }
}

pub(super) fn revision(value: u64) -> Revision {
    Revision::new(value).expect("positive revision")
}

fn prepared_create(provider_kind: ProviderKind, name: &str) -> PreparedCredentialCreate {
    prepared_create_with_id(provider_kind, "acct_prepared", name)
}

pub(super) fn prepared_create_with_id(
    provider_kind: ProviderKind,
    account_id: &str,
    name: &str,
) -> PreparedCredentialCreate {
    let now = Utc::now();
    PreparedCredentialCreate {
        preserve_catalog_etag: None,
        model_access: Default::default(),
        outbound_proxy: None,
        account_id: ProviderAccountId::new(account_id).expect("prepared account ID"),
        provider_kind,
        name: name.to_owned(),
        email: Some("prepared@example.invalid".to_owned()),
        upstream_user_id: Some("prepared-user".to_owned()),
        upstream_account_id: None,
        plan_type: Some("test".to_owned()),
        authentication_kind: "oauth".to_owned(),
        provider_material: document(),
        has_refresh_token: true,
        access_token_expires_at: Some(now + TimeDelta::hours(1)),
        next_refresh_at: Some(now + TimeDelta::minutes(30)),
        enabled: true,
        credential_state: CredentialState::Ready,
        credential_observed_at: now,
    }
}

fn rotation_result(command: CredentialRotationCommit) -> CredentialMutationResult {
    CredentialMutationResult {
        config_revision: revision(2),
        account_id: command.prepared.account_id,
        credential_revision: Some(revision(
            command.prepared.expected_credential_revision.get() + 1,
        )),
    }
}

fn plugin_rotation_facts(account: &AccountRecord) -> PreparedCredentialRotationFacts {
    PreparedCredentialRotationFacts {
        account_id: ProviderAccountId::new(account.id.clone()).expect("account ID"),
        provider_kind: account.provider_kind.clone(),
        expected_credential_revision: account.credential_revision,
        replacement_identity: None,
        name: "plugin refreshed account".to_owned(),
        email: account.email.clone(),
        plan_type: account.plan_type.clone(),
        preserve_profile: true,
        preserve_catalog_etag: None,
        preserve_credential_state: false,
        preserve_access_token_expiry: false,
        provider_material: document(),
        has_refresh_token: account.has_refresh_token,
        access_token_expires_at: account.access_token_expires_at,
        next_refresh_at: account.next_refresh_at,
    }
}

fn empty_profile_statistics() -> ProviderProfileStatistics {
    ProviderProfileStatistics {
        display_name: Some("Preview user".to_owned()),
        username: None,
        image_url: None,
        has_stats_error: false,
        summary: ProviderProfileStatisticsSummary {
            total_text_tokens: Some(123),
            peak_tokens: None,
            longest_task_duration_ms: None,
            current_streak_days: None,
            longest_streak_days: None,
        },
        daily_usage: None,
        activity_insights: ProviderProfileActivityInsights {
            fast_mode_percent: None,
            reasoning_effort: None,
            reasoning_effort_percent: None,
            skills_explored: None,
            total_skills_used: None,
            total_threads: None,
            invocations: None,
        },
    }
}

fn personal_info_subscription() -> ProviderSubscription {
    ProviderSubscription {
        upstream: OpaqueProviderData::new(Default::default()),
        starts_at: None,
        expires_at: Some(Utc::now()),
        plan_type: Some("plus".to_owned()),
        is_active: Some(true),
        is_delinquent: Some(false),
        delinquent_since: None,
        grace_ends_at: None,
        will_renew: Some(true),
        billing_period: Some("monthly".to_owned()),
        billing_currency: Some("USD".to_owned()),
        observed_at: Utc::now(),
    }
}

#[tokio::test]
async fn subscription_queries_only_the_bound_account_and_keeps_a_plan_without_a_period() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let mut plan = personal_info_subscription();
    plan.expires_at = None;
    *provider.subscription_result.lock().unwrap() = Ok(Some(plan.clone()));
    let services =
        accounts_service(provider, FakeAccountStore::new("openai", events.clone())).await;
    let account_id = ProviderAccountId::new("acct_test").unwrap();
    assert!(
        services
            .accounts()
            .subscription(&account_id, Some("proxy_other"))
            .await
            .is_err()
    );
    assert_eq!(
        services
            .accounts()
            .subscription(&account_id, None)
            .await
            .unwrap(),
        Some(plan)
    );
    assert_eq!(
        recorded(&events),
        [
            "store.load_account",
            "store.load_account",
            "provider.subscription"
        ]
    );
    assert!(
        services
            .accounts()
            .personal_info(&account_id)
            .await
            .unwrap()
            .subscription
            .is_none()
    );
}

#[tokio::test]
async fn public_service_subscription_checks_binding_and_preserves_unknown_fields() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let mut account = account_record("openai");
    account.outbound_proxy_id = Some("proxy_bound".into());
    account.outbound_proxy =
        Some(gateway_core::account::OutboundProxy::parse("http://proxy.example:8080").unwrap());
    let mut plan = personal_info_subscription();
    plan.is_delinquent = None;
    plan.will_renew = Some(false);
    let upstream = json!({
        "id": "subscription-test", "plan_type": "plus",
        "future": {"status": [false, null, 42, "new"]},
    });
    plan.upstream = OpaqueProviderData::new(upstream.as_object().unwrap().clone());
    *provider.subscription_result.lock().unwrap() = Ok(Some(plan));
    let services = accounts_service(
        provider.clone(),
        FakeAccountStore::with_account(account, events.clone()),
    )
    .await;
    let registry = services.public_services();
    let operation = "accounts.subscription";
    let bound = serde_json::json!(["acct_test", "proxy_bound"]);
    let error = registry
        .call(operation, serde_json::json!(["acct_test", "proxy_other"]))
        .await
        .unwrap_err();
    assert_eq!(error.kind, "conflict");
    assert_eq!(recorded(&events), ["store.load_account"]);
    let data = registry.call(operation, bound.clone()).await.unwrap();
    assert_eq!(data["plan_type"], "plus");
    assert_eq!(data.get("is_delinquent"), Some(&serde_json::Value::Null));
    assert_eq!(data["will_renew"], false);
    assert_eq!(data["upstream"], upstream);
    *provider.subscription_result.lock().unwrap() = Err(ProviderAdminErrorKind::Conflict);
    assert_eq!(
        registry
            .call(operation, bound.clone())
            .await
            .unwrap_err()
            .kind,
        "conflict"
    );
    *provider.subscription_result.lock().unwrap() = Ok(None);
    assert!(registry.call(operation, bound).await.unwrap().is_null());
}

#[tokio::test]
async fn personal_info_should_query_both_parts_concurrently_once_on_every_request() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let subscription = personal_info_subscription();
    *provider.subscription_result.lock().unwrap() = Ok(Some(subscription.clone()));
    *provider.personal_info_barrier.lock().unwrap() = Some(Arc::new(tokio::sync::Barrier::new(2)));
    let store = FakeAccountStore::new("openai", events.clone());
    let services = accounts_service(provider, store).await;
    let account_id = ProviderAccountId::new("acct_test").unwrap();

    for _ in 0..2 {
        let info = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            services.accounts().personal_info(&account_id),
        )
        .await
        .expect("两项查询应并发执行")
        .unwrap();
        assert_eq!(info.profile.unwrap(), empty_profile_statistics());
        assert_eq!(info.subscription, Some(subscription.clone()));
    }
    assert_eq!(
        recorded(&events),
        [
            "store.load_account",
            "provider.profile_statistics",
            "provider.subscription",
            "store.load_account",
            "store.load_account",
            "provider.profile_statistics",
            "provider.subscription",
            "store.load_account",
        ]
    );
}

#[tokio::test]
async fn personal_info_should_keep_profile_when_subscription_is_missing_or_fails() {
    for subscription in [Ok(None), Err(ProviderAdminErrorKind::Unavailable)] {
        let provider = FakeProviderAdmin::new("openai", events());
        *provider.subscription_result.lock().unwrap() = subscription;
        let services = accounts_service(provider, FakeAccountStore::new("openai", events())).await;
        let info = services
            .accounts()
            .personal_info(&ProviderAccountId::new("acct_test").unwrap())
            .await
            .unwrap();
        assert_eq!(info.profile.unwrap(), empty_profile_statistics());
        assert_eq!(info.subscription, None);
    }
}

#[tokio::test]
async fn personal_info_should_keep_subscription_when_profile_fails() {
    use gateway_admin::model::problem::ProviderError;

    let provider = FakeProviderAdmin::new("openai", events());
    *provider.profile_result.lock().unwrap() =
        Err(ProviderAdminError::from(ProviderError::ProfileQueryFailed)
            .with_message("private profile response"));
    let subscription = personal_info_subscription();
    *provider.subscription_result.lock().unwrap() = Ok(Some(subscription.clone()));
    let services = accounts_service(provider, FakeAccountStore::new("openai", events())).await;
    let info = services
        .accounts()
        .personal_info(&ProviderAccountId::new("acct_test").unwrap())
        .await
        .unwrap();
    let error = info.profile.unwrap_err();
    assert_eq!(
        error.kind(),
        gateway_admin::model::AdminErrorKind::BadGateway
    );
    let problem = error.into_problem();
    assert_eq!(problem.type_uri, "/problems/provider/profile-query-failed");
    assert_eq!(problem.status, 502);
    assert!(
        !serde_json::to_string(&problem)
            .unwrap()
            .contains("private profile response")
    );
    assert_eq!(info.subscription, Some(subscription));
}

#[tokio::test]
async fn personal_info_should_reject_missing_account_before_querying_provider() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    store.set_accounts(Vec::new());
    let services = accounts_service(provider, store).await;
    let error = services
        .accounts()
        .personal_info(&ProviderAccountId::new("acct_test").unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::NotFound);
    assert_eq!(recorded(&events), ["store.load_account"]);
}

#[tokio::test]
async fn personal_info_should_discard_results_when_account_changes_during_query() {
    for change in 0..5 {
        let provider = FakeProviderAdmin::new("openai", events());
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        *provider.personal_info_barrier.lock().unwrap() = Some(barrier.clone());
        let store = FakeAccountStore::new("openai", events());
        let services = accounts_service(provider, store.clone()).await;
        let account_id = ProviderAccountId::new("acct_test").unwrap();
        let mutate = async {
            barrier.wait().await;
            let mut accounts = store.accounts.lock().unwrap().clone();
            match change {
                0 => accounts[0].credential_revision = revision(99),
                1 => accounts[0].upstream_account_id = Some("changed-account".to_owned()),
                2 => accounts[0].upstream_user_id = Some("changed-user".to_owned()),
                3 => accounts[0].provider_kind = ProviderKind::new("xai").unwrap(),
                _ => accounts.clear(),
            }
            store.set_accounts(accounts);
            barrier.wait().await;
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(services.accounts().personal_info(&account_id), mutate)
        })
        .await
        .unwrap();
        let expected = if change == 4 {
            gateway_admin::model::AdminErrorKind::NotFound
        } else {
            gateway_admin::model::AdminErrorKind::Conflict
        };
        assert_eq!(result.unwrap_err().kind(), expected);
    }
}

async fn accounts_service(
    provider: Arc<FakeProviderAdmin>,
    store: Arc<FakeAccountStore>,
) -> AdminServices {
    accounts_service_with_probe(provider, store, Arc::new(SuccessfulAccountProbe)).await
}

async fn accounts_service_with_probe(
    provider: Arc<FakeProviderAdmin>,
    store: Arc<FakeAccountStore>,
    probe: Arc<dyn AccountProbe>,
) -> AdminServices {
    super::AdminHarness::new()
        .accounts(store)
        .settings(Arc::new(StaticSettingsStore::default()))
        .provider(provider)
        .probe(probe)
        .build()
        .await
}

struct SuccessfulAccountProbe;

impl AccountProbe for SuccessfulAccountProbe {
    fn probe(
        &self,
        _: AccountProbeRequest,
        _: Option<Arc<gateway_core::routing::RuntimeSnapshot>>,
    ) -> BoxFuture<'_, Result<AccountProbeResult, AccountProbeError>> {
        Box::pin(async {
            Ok(AccountProbeResult {
                text: vec!["OK".to_owned()],
            })
        })
    }
}

struct FailingAccountProbe;

impl AccountProbe for FailingAccountProbe {
    fn probe(
        &self,
        _: AccountProbeRequest,
        _: Option<Arc<gateway_core::routing::RuntimeSnapshot>>,
    ) -> BoxFuture<'_, Result<AccountProbeResult, AccountProbeError>> {
        Box::pin(async {
            let detail = ClientVisibleUpstreamError::new(
                "included usage exhausted",
                Some("usage_exhausted".to_owned()),
                Some("invalid_request_error".to_owned()),
            );
            Err(AccountProbeError::new(
                GatewayError::new(
                    GatewayErrorKind::RateLimited,
                    "upstream capacity is temporarily unavailable",
                )
                .with_client_visible_upstream_error(detail),
                AccountProbeErrorSource::Upstream,
                Some(UpstreamSendState::NotSent),
                None,
            ))
        })
    }
}

struct FreeModelQuotaProbe {
    store: Arc<FakeAccountStore>,
}

impl AccountProbe for FreeModelQuotaProbe {
    fn probe(
        &self,
        _: AccountProbeRequest,
        _: Option<Arc<gateway_core::routing::RuntimeSnapshot>>,
    ) -> BoxFuture<'_, Result<AccountProbeResult, AccountProbeError>> {
        Box::pin(async move {
            self.store.set_account_after_probe(account_record("xai"));
            Err(AccountProbeError::new(
                GatewayError::new(
                    GatewayErrorKind::RateLimited,
                    "xAI free model quota is exhausted",
                ),
                AccountProbeErrorSource::Provider,
                Some(UpstreamSendState::NotSent),
                None,
            ))
        })
    }
}

fn store_unavailable() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Unavailable,
        "test account",
        "unavailable",
    )
}

fn unsupported() -> ProviderAdminError {
    ProviderAdminError::new(ProviderAdminErrorKind::Unsupported)
}

pub(super) fn import_settings() -> gateway_admin::model::accounts::AccountImportSettings {
    gateway_admin::model::accounts::AccountImportSettings {
        platform_icon: None,
        name: None,
        notes: Some("团队备用".to_owned()),
        model_access: Default::default(),
        enabled: false,
        rpm_limit: None,
        concurrency_limit: Some(
            gateway_core::account::AccountConcurrencyLimit::new(3).expect("concurrency"),
        ),
        weight: gateway_core::account::AccountWeight::new(7).expect("weight"),
        group_ids: vec![
            gateway_core::routing::AccountGroupId::new("grp_00000000000000000000000000000091")
                .expect("group ID"),
        ],
    }
}

#[tokio::test]
async fn unregistered_provider_accounts_have_no_live_management_capabilities() {
    let provider = FakeProviderAdmin::new("openai", events());
    let store = FakeAccountStore::with_account(account_record("retired-provider"), events());
    let services = accounts_service(provider, store).await;
    let page = services
        .accounts()
        .list(account_list_query(20))
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(
        page.items[0].account.provider_kind.as_str(),
        "retired-provider"
    );
    assert_eq!(page.items[0].capabilities, Default::default());
}

#[tokio::test]
async fn plugin_quota_refresh_uses_native_provider_without_changing_configuration() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    let access = gateway_admin::initialize_plugin_accounts(
        ProviderAdminRegistry::new([provider.clone() as Arc<dyn ProviderAdmin>]).unwrap(),
        store.clone(),
        Arc::new(RecordingAccountPublication(events.clone())),
        None,
    );
    let id = ProviderAccountId::new("acct_test").unwrap();
    store.set_accounts(vec![paused_account("openai")]);
    access.get_quota(&id).await.unwrap();
    assert_eq!(
        access.refresh_quota(&id).await.unwrap_err().kind(),
        gateway_admin::model::AdminErrorKind::Conflict
    );
    store.set_accounts(vec![account_record("openai")]);
    access.refresh_quota(&id).await.unwrap();
    assert_eq!(
        provider.quota_requests(),
        vec![
            ProviderQuotaRequest {
                account_id: id.clone(),
                refresh: false,
                rolling_usage: None
            },
            ProviderQuotaRequest {
                account_id: id,
                refresh: true,
                rolling_usage: None
            },
        ]
    );
    assert!(!recorded(&events).contains(&"snapshot.publish_committed"));
}

struct CapacityRuntime {
    counts: Option<BTreeMap<String, u64>>,
    fail: bool,
    reads: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl AccountRuntimeStore for CapacityRuntime {
    async fn account_concurrency(
        &self,
        _: &str,
        _: u64,
        _: u32,
    ) -> AdminStoreResult<gateway_admin::model::accounts::AccountConcurrencyPage> {
        Err(gateway_admin::ports::store::AdminStoreError::new(
            gateway_admin::ports::store::AdminStoreErrorKind::Unavailable,
            "account concurrency",
            "not configured in this fixture",
        ))
    }

    async fn active_rate_limits(&self) -> AdminStoreResult<AccountRuntimeSnapshot> {
        Ok(AccountRuntimeSnapshot::default())
    }

    async fn account_runtime(&self, _: &[String]) -> AdminStoreResult<AccountRuntimeSnapshot> {
        panic!("列表已查询全局限流状态，分页后只需要在途租约")
    }

    async fn account_in_flight(
        &self,
        ids: &[String],
    ) -> AdminStoreResult<Option<BTreeMap<String, u64>>> {
        self.reads.lock().unwrap().push(ids.to_vec());
        if self.fail {
            return Err(store_unavailable());
        }
        Ok(self.counts.clone())
    }

    async fn active_freezes(
        &self,
    ) -> AdminStoreResult<BTreeMap<String, gateway_admin::model::accounts::AccountFreeze>> {
        Ok(BTreeMap::new())
    }

    async fn finish_freeze(
        &self,
        _: &str,
        _: &gateway_admin::model::accounts::AccountFreeze,
        _: Option<chrono::DateTime<Utc>>,
    ) -> AdminStoreResult<bool> {
        Ok(false)
    }
}

#[tokio::test]
async fn account_capacity_should_batch_page_ids_and_distinguish_idle_from_unavailable() {
    for (counts, fail, expected) in [
        (
            Some(BTreeMap::from([("acct_test".to_owned(), 3)])),
            false,
            Some(3),
        ),
        (Some(BTreeMap::new()), false, Some(0)),
        (None, false, None),
        (None, true, None),
    ] {
        for empty in [false, true] {
            let runtime = Arc::new(CapacityRuntime {
                counts: counts.clone(),
                fail,
                reads: Mutex::default(),
            });
            let mut account = account_record("openai");
            account.concurrency_limit = gateway_core::account::AccountConcurrencyLimit::new(5);
            let store = FakeAccountStore::with_account(account, events());
            if empty {
                store.set_accounts(Vec::new());
            }
            let provider = FakeProviderAdmin::new("openai", events());
            let services = super::AdminHarness::new()
                .accounts(store.clone())
                .account_runtime(runtime.clone())
                .settings(Arc::new(StaticSettingsStore::default()))
                .provider(provider.clone())
                .build()
                .await;
            let page = services
                .accounts()
                .list(account_list_query(20))
                .await
                .unwrap();
            if empty {
                assert!(page.items.is_empty());
                assert!(runtime.reads.lock().unwrap().is_empty());
                assert!(store.usage_queries.lock().unwrap().is_empty());
                assert!(store.quota_window_queries().is_empty());
                assert!(recorded(&provider.events).is_empty());
                assert!(provider.quota_requests().is_empty());
            } else {
                assert_eq!(
                    *runtime.reads.lock().unwrap(),
                    [vec!["acct_test".to_owned()]]
                );
                assert_eq!(page.items[0].capacity.used_slots, expected);
                assert_eq!(page.items[0].capacity.total_slots, Some(5));
            }
        }
    }
}

struct FakeResetCreditGuard {
    _lock: tokio::sync::OwnedMutexGuard<()>,
    lose_on_check: Option<usize>,
}

#[async_trait]
impl ResetCreditGuard for FakeResetCreditGuard {
    async fn check(&mut self) -> AdminStoreResult<()> {
        if let Some(index) = &mut self.lose_on_check {
            *index = index.saturating_sub(1);
            if *index == 0 {
                return Err(AdminStoreError::new(
                    AdminStoreErrorKind::Unavailable,
                    "reset-credit automation",
                    "lost reset-credit lock",
                ));
            }
        }
        Ok(())
    }
}

#[async_trait]
impl gateway_admin::ports::reset_credit_automation::ResetCreditAutomationStore
    for FakeAccountStore
{
    async fn try_lock_reset_credit(
        &self,
        account_id: &str,
    ) -> AdminStoreResult<Option<Box<dyn ResetCreditGuard>>> {
        let lock = self
            .reset_credit_locks
            .lock()
            .unwrap()
            .entry(account_id.to_owned())
            .or_default()
            .clone();
        let Ok(guard) = lock.try_lock_owned() else {
            return Ok(None);
        };
        Ok(Some(Box::new(FakeResetCreditGuard {
            _lock: guard,
            lose_on_check: self.lose_reset_credit_lock_on_check.lock().unwrap().take(),
        })))
    }

    async fn reset_credit_automation(
        &self,
        account_id: &str,
    ) -> AdminStoreResult<
        Option<gateway_admin::model::reset_credit_automation::ResetCreditAutomation>,
    > {
        Ok(self.automations.lock().unwrap().get(account_id).cloned())
    }
    async fn due_reset_credit_automations(
        &self,
        now: chrono::DateTime<Utc>,
        limit: u32,
    ) -> AdminStoreResult<Vec<String>> {
        let records = self.automations.lock().unwrap();
        let mut due = records
            .values()
            .filter(|r| r.enabled && r.next_run_at <= now)
            .collect::<Vec<_>>();
        due.sort_by_key(|r| r.next_run_at);
        Ok(due
            .into_iter()
            .take(limit as usize)
            .map(|r| r.account_id.clone())
            .collect())
    }
    async fn save_reset_credit_automation(
        &self,
        record: &gateway_admin::model::reset_credit_automation::ResetCreditAutomation,
        context: Option<&MutationContext>,
    ) -> AdminStoreResult<u64> {
        let mut records = self.automations.lock().unwrap();
        if let Some(concurrent) = self.automation_before_save.lock().unwrap().take() {
            records.insert(concurrent.account_id.clone(), concurrent);
        }
        if records.get(&record.account_id).map_or(0, |r| r.revision) != record.revision {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::Conflict,
                "automation",
                "stale revision",
            ));
        }
        let mut next = record.clone();
        next.revision += 1;
        let revision = next.revision;
        records.insert(next.account_id.clone(), next);
        if let Some(context) = context {
            self.record_context(context);
        }
        Ok(revision)
    }
}

#[test]
fn native_registration_cannot_claim_the_plugin_provider_namespace() {
    for kind in ["p-team-a", "P-team-a"] {
        let provider = FakeProviderAdmin::new(kind, events());
        assert!(matches!(
            ProviderAdminRegistry::new([provider as Arc<dyn ProviderAdmin>]),
            Err(error) if error.kind() == ProviderAdminErrorKind::Conflict
        ));
    }
}

#[tokio::test]
async fn plugin_owned_accounts_are_hidden_from_native_credentials_and_account_operations() {
    use gateway_admin::model::AdminErrorKind;
    let events = events();
    let store = FakeAccountStore::new("p-team-a", events.clone());
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let access = gateway_admin::initialize_plugin_accounts(
        ProviderAdminRegistry::new([provider.clone() as Arc<dyn ProviderAdmin>]).unwrap(),
        store.clone(),
        Arc::new(RecordingAccountPublication(events.clone())),
        None,
    );
    let id = ProviderAccountId::new("acct_test").unwrap();
    assert_eq!(
        access.get_runtime(&id).await.unwrap_err().kind(),
        AdminErrorKind::NotFound
    );
    assert_eq!(
        access.get_credential(&id).await.unwrap_err().kind(),
        AdminErrorKind::NotFound
    );
    let mut query = account_list_query(20);
    query.provider_kind = Some(ProviderKind::new("p-team-a").unwrap());
    let account_query = gateway_admin::model::provider_credentials::PluginAccountListQuery {
        provider_kind: query.provider_kind.clone(),
        cursor: None,
        limit: query.page_size,
    };
    assert_eq!(
        access.list(account_query).await.unwrap_err().kind(),
        AdminErrorKind::Invalid
    );
    let services = accounts_service(provider, store.clone()).await;
    assert!(
        matches!(services.accounts().list(query).await,Err(error) if error.kind()==AdminErrorKind::Invalid)
    );
    assert_eq!(
        services
            .accounts()
            .refresh(&context("refresh"), id.clone())
            .await
            .unwrap_err()
            .kind(),
        AdminErrorKind::NotFound
    );
    assert!(
        services
            .accounts()
            .export(&context("export"), vec![id])
            .await
            .is_err()
    );
    assert!(!recorded(&events).contains(&"store.load_credentials_for_export"));
    assert!(store.audit_requests().is_empty());
}
