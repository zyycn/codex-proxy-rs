//! 插件集成测试的专用存储环境、账号与 Client Key 数据准备

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use gateway_admin::{
    AdminConfig, ClientConfig, InitialAdminPassword,
    model::{
        AdminError, MutationActor, MutationContext,
        client_distribution::CodexDesktopWindowsDownloads,
        plugins::{
            PluginSource,
            distribution::{
                DownloadedPlugin, GithubReleaseQuery, PluginRelease, PluginUpdateSource,
                RemotePluginLocation, SourceCredential,
            },
            instances::{
                PluginCapabilityBinding, PluginFailurePolicy, PluginFrontendIdentityBinding,
                PluginInstance,
            },
        },
        proxies::ProxyTestResult,
        system::{SystemOperationAccepted, SystemUpdateDetail, SystemUpdateStatus, SystemVersion},
    },
    ports::{
        client_distribution::ClientDistributionResolver,
        plugin_accounts::PluginAccountAccess,
        plugins::{PluginDistribution, PluginPackageInspector},
        pricing::PricingSource,
        proxy::ProxyProbe,
        system::{SystemOperationError, SystemOperations, SystemUpdateEventStream},
    },
};
use gateway_core::account::FastMode;
use gateway_plugin_runtime::{
    PackageInspector, PackageLimits, PluginRuntime, PluginRuntimeConfig, RpcLimits,
};
use gateway_plugin_sdk::{Capability, Contributions, Stage};
use gateway_store::{StoreBundle, StoreConfig};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;

pub struct Environment {
    pub store: StoreBundle,
    pub directory: tempfile::TempDir,
    admin: sqlx::PgPool,
    schema: String,
    plugin_accounts: std::sync::Mutex<BTreeMap<usize, Arc<dyn PluginAccountAccess>>>,
}

impl Environment {
    /// 只阻塞本夹具的任务绑定写入；确认另一连接已等锁后才允许测试取消请求
    pub async fn hold_endpoint_binding<T: std::fmt::Debug>(
        &self,
        event: impl Future<Output = T>,
    ) -> sqlx::Transaction<'static, sqlx::Postgres> {
        let table = format!("{}.plugin_endpoint_accounts", self.schema);
        let mut lock = self.admin.begin().await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "lock table {table} in share mode"
        )))
        .execute(&mut *lock)
        .await
        .unwrap();
        let blocked = async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "select exists(select from pg_locks where not granted
                     and relation = to_regclass($1) and mode = 'RowExclusiveLock')",
                )
                .bind(&table)
                .fetch_one(&mut *lock)
                .await
                .unwrap();
                if waiting {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            result = event => panic!("binding returned prematurely: {result:?}"),
            result = tokio::time::timeout(std::time::Duration::from_secs(5), blocked) => result.unwrap(),
        }
        lock
    }

    pub async fn assert_cancelled_endpoint_charges(&self, key: &str) {
        let query = format!(
            "select outcome, attempt_count, downstream_committed_at is null,
                    input_tokens = 7 and output_tokens = 2, cost_amount = 0.125,
                    daily_used_usd = 3.25 and weekly_used_usd = 4.25
             from {0}.model_requests mr join {0}.client_api_key_budget_windows bw
             on mr.client_api_key_ref=bw.client_api_key_id where mr.client_api_key_ref=$1",
            self.schema
        );
        let rows: Vec<(String, i32, bool, bool, bool, bool)> =
            sqlx::query_as(sqlx::AssertSqlSafe(query))
                .bind(key)
                .fetch_all(&self.admin)
                .await
                .unwrap();
        assert_eq!(
            rows,
            vec![("cancelled".into(), 1, true, true, true, true); 2]
        );
    }

    pub async fn active_usage_transactions(&self) -> i64 {
        sqlx::query_scalar(
            "select count(distinct a.pid) from pg_stat_activity a
             join pg_locks l on l.pid=a.pid
             join pg_class c on c.oid=l.relation
             join pg_namespace n on n.oid=c.relnamespace
             where n.nspname=$1 and c.relname='model_requests'
             and a.xact_start is not null",
        )
        .bind(&self.schema)
        .fetch_one(&self.admin)
        .await
        .unwrap()
    }

    pub async fn refresh_usage_analytics(&self) {
        use gateway_store::postgres::{ObservabilityQueryBudget, PgRequestAnalyticsRepository};
        use std::time::Duration;

        let options = self
            .admin
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", self.schema.as_str())]);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let budget =
            ObservabilityQueryBudget::try_new(1, Duration::from_secs(5), Duration::from_secs(10))
                .unwrap();
        let analytics = PgRequestAnalyticsRepository::new(pool.clone(), budget);
        for _ in 0..10 {
            analytics.maintain(100).await.unwrap();
            let status = analytics.status().await.unwrap();
            if !status.building && status.pending_requests == 0 && status.pending_buckets == 0 {
                pool.close().await;
                return;
            }
        }
        panic!("usage analytics did not become ready");
    }

    pub async fn client_key(&self, id: &str, plaintext: &str) {
        self.client_key_with_limits(id, plaintext, gateway_core::policy::RateLimits::unlimited())
            .await;
    }

    pub async fn seed_client_key_budget(&self, id: &str) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update {}.client_api_keys set daily_limit_usd=10, weekly_limit_usd=20 where id=$1",
            self.schema
        )))
        .bind(id)
        .execute(&self.admin)
        .await
        .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into {}.client_api_key_budget_windows
             (client_api_key_id, daily_start, daily_end, daily_used_usd, weekly_start, weekly_end, weekly_used_usd)
             values ($1, now(), now()+interval '1 day', 3, now(), now()+interval '7 days', 4)",
            self.schema
        )))
        .bind(id)
        .execute(&self.admin).await.unwrap();
    }

    pub async fn restore_weekly_budget_without_charge_history(&self, id: &str) {
        // 模拟业务恢复后只有累计金额、窗口早于费用历史起点的账本
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update {}.client_api_key_budget_windows set
             weekly_start=date_trunc('milliseconds', now()) - interval '1 hour' + interval '456 microseconds',
             weekly_end=date_trunc('milliseconds', now()) + interval '1 day' + interval '789 microseconds',
             charge_history_since=now() where client_api_key_id=$1",
            self.schema
        )))
        .bind(id)
        .execute(&self.admin)
        .await
        .unwrap();
    }

    pub async fn client_key_with_limits(
        &self,
        id: &str,
        plaintext: &str,
        limits: gateway_core::policy::RateLimits,
    ) {
        self.client_key_with_limits_and_groups(id, plaintext, limits, Vec::new())
            .await;
    }

    pub async fn client_key_with_limits_and_groups(
        &self,
        id: &str,
        plaintext: &str,
        limits: gateway_core::policy::RateLimits,
        group_ids: Vec<gateway_core::routing::AccountGroupId>,
    ) {
        use gateway_admin::model::client_keys::NewClientKey;
        use gateway_core::{engine::budget::ClientBudgetLimits, policy::ClientApiKeyId};

        self.store
            .admin_ports()
            .client_keys()
            .create_client_key(
                NewClientKey {
                    validity: Default::default(),
                    peer_sharing: Default::default(),
                    request_profile_overrides: BTreeMap::new(),
                    id: ClientApiKeyId::new(id).unwrap(),
                    name: format!("fixture {id}"),
                    label: None,
                    group_ids,
                    limits,
                    budget: ClientBudgetLimits::default(),
                    plaintext: plaintext.to_owned(),
                },
                &mutation(),
            )
            .await
            .unwrap();
    }

    pub async fn account_group_with_account(
        &self,
        account: &gateway_core::account::ProviderAccountId,
    ) -> gateway_core::routing::AccountGroupId {
        use gateway_admin::model::account_groups::{AccountGroupColor, NewAccountGroup};
        use gateway_core::routing::AccountGroupId;

        let id = AccountGroupId::new(format!("grp_{}", uuid::Uuid::new_v4().simple())).unwrap();
        self.store
            .admin_ports()
            .account_groups()
            .create_account_group(
                NewAccountGroup {
                    permissions: Default::default(),
                    model_access: Default::default(),
                    fast_mode: FastMode::Default,
                    id: id.clone(),
                    name: format!("fixture {}", id.as_str()),
                    description: None,
                    color: AccountGroupColor::parse("#2563EBFF").unwrap(),
                },
                &mutation(),
            )
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "insert into {}.account_group_accounts
             (account_group_id, provider_account_id, created_at) values ($1, $2, now())",
            self.schema
        )))
        .bind(id.as_str())
        .bind(account.as_str())
        .execute(&self.admin)
        .await
        .unwrap();
        id
    }

    pub async fn set_account_group_enabled(
        &self,
        id: gateway_core::routing::AccountGroupId,
        enabled: bool,
    ) {
        use gateway_admin::model::account_groups::SetAccountGroupEnabled;

        self.store
            .admin_ports()
            .account_groups()
            .set_account_group_enabled(SetAccountGroupEnabled { id, enabled }, &mutation())
            .await
            .unwrap();
    }

    pub async fn plugin(
        &self,
        configuration: serde_json::Value,
    ) -> (Arc<PluginRuntime>, gateway_core::CoreBundle) {
        self.install_plugin(configuration).await;
        self.runtime().await
    }

    pub async fn install_plugin(&self, configuration: serde_json::Value) {
        let plugin_id = configuration
            .get("plugin_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| super::DEFAULT_PLUGIN_ID.to_owned());
        let mut contributes = Contributions::new();
        if configuration.get("provider_registration").is_some() {
            contributes.extend([super::contribution_for_id(
                &plugin_id,
                Capability::Provider,
                vec![Stage::Registration],
                vec![],
                vec![],
            )]);
        }
        if configuration.get("maintenance_fixture").is_some() {
            contributes.extend([super::contribution_for_id(
                &plugin_id,
                Capability::Maintenance,
                vec![Stage::Maintenance],
                vec![],
                vec![],
            )]);
        }

        if configuration.get("command_registration").is_some() {
            contributes.extend([super::contribution_for_id(
                &plugin_id,
                Capability::CommandLine,
                vec![Stage::CommandLine],
                vec![],
                vec![],
            )]);
        }
        if configuration.get("management_registration").is_some() {
            contributes.extend([super::contribution_for_id(
                &plugin_id,
                Capability::Management,
                vec![Stage::Management],
                vec![],
                vec![],
            )]);
        }
        let has_upstream_adapter = configuration.get("upstream_registration").is_some();
        if has_upstream_adapter {
            contributes.extend([super::contribution_for_id(
                &plugin_id,
                Capability::UpstreamAdapter,
                vec![Stage::Upstream],
                vec!["openai".into()],
                vec!["openai".into()],
            )]);
        }
        let has_service = configuration["service"] == true;
        let has_http = configuration["http"] == true;
        let has_middleware =
            configuration.get("middleware_marker").is_some() || has_service || has_http;
        if has_middleware {
            contributes.extend([super::contribution_for_id(
                &plugin_id,
                Capability::Middleware,
                vec![if has_service {
                    Stage::Service
                } else if has_http {
                    Stage::Http
                } else {
                    Stage::Request
                }],
                vec![if has_service {
                    "service".into()
                } else if has_http {
                    "http".into()
                } else {
                    "openai".into()
                }],
                vec![if has_service {
                    "service".into()
                } else if has_http {
                    "http".into()
                } else {
                    "openai".into()
                }],
            )]);
        }
        let frontend_authentication = configuration
            .get("frontend_authentication_result")
            .is_some()
            .then(|| {
                (
                    configuration["frontend_authentication_principal"]
                        .as_str()
                        .unwrap_or("fixture-principal")
                        .to_owned(),
                    configuration["frontend_authentication_client_key_id"]
                        .as_str()
                        .expect("frontend auth fixture client key ID")
                        .to_owned(),
                    configuration["frontend_authentication_exclusive"]
                        .as_bool()
                        .unwrap_or(false),
                )
            });
        if frontend_authentication.is_some() {
            contributes.extend([super::contribution_for_id(
                &plugin_id,
                Capability::FrontendAuthentication,
                vec![Stage::Authentication],
                vec![],
                vec![],
            )]);
        }
        let has_model_router = configuration.get("route_decision").is_some()
            || configuration.get("nested_model_fixture").is_some()
            || configuration.get("affinity_fixture").is_some();
        if has_model_router {
            contributes.extend([super::contribution_for_id(
                &plugin_id,
                Capability::ModelRouter,
                vec![Stage::Routing],
                vec![],
                vec![],
            )]);
        }
        let has_scheduler = configuration.get("schedule_decision").is_some()
            || configuration.get("schedule_pick_index").is_some()
            || configuration.get("schedule_fault").is_some();
        if has_scheduler {
            contributes.extend([super::contribution_for_id(
                &plugin_id,
                Capability::Scheduler,
                vec![Stage::Scheduling],
                vec![],
                vec![],
            )]);
        }
        let has_retry = configuration.get("retry_decision").is_some();
        if has_retry {
            contributes.extend([super::contribution_for_id(
                &plugin_id,
                Capability::RetryPolicy,
                vec![Stage::Retry],
                vec![],
                vec![],
            )]);
        }
        let service_worker = (has_service || has_http)
            .then(|| std::fs::read(env!("CARGO_BIN_EXE_gateway-plugin-test-middleware")).unwrap());
        let worker = service_worker.as_deref().unwrap_or_else(|| super::worker());
        let archive = super::package_with_contributions_for_id(worker, &plugin_id, contributes);
        let inspector = PackageInspector::new(PackageLimits::default(), "1.0.0".parse().unwrap());
        let artifact = inspector
            .inspect(Arc::clone(&archive), None)
            .await
            .unwrap_or_else(|error| {
                let validation = gateway_plugin_runtime::ValidatedPackage::read(
                    archive,
                    None,
                    PackageLimits::default(),
                )
                .err();
                panic!("测试插件包校验失败：{error:?}; {validation:?}");
            });
        let store = self.store.admin_ports().plugins();
        let mutation = mutation();
        let installed = store
            .install_artifact(artifact, PluginSource::Upload, &mutation)
            .await
            .unwrap();
        let installed = store
            .accept_artifact(&installed.artifact.metadata.sha256, &mutation)
            .await
            .unwrap();
        let instance = PluginInstance {
            id: uuid::Uuid::new_v4().to_string(),
            name: "provider".into(),
            artifact_sha256: installed.artifact.metadata.sha256,
            enabled: true,
            trusted_process: true,
            configuration,
            secrets: BTreeMap::new(),

            bindings: [
                has_retry.then(|| PluginCapabilityBinding {
                    contribution: format!("{plugin_id}.retryPolicy"),
                    stage: "retry".into(),
                    order: 0,
                    failure_policy: PluginFailurePolicy::Reject,
                    client_key_ids: vec![],
                    account_group_ids: vec![],
                    provider_ids: vec![],
                    models: vec![],
                    event: None,
                    identity_bindings: vec![],
                }),
                has_upstream_adapter.then(|| PluginCapabilityBinding {
                    contribution: format!("{plugin_id}.upstreamAdapter"),
                    stage: "upstream".into(),
                    order: 0,
                    failure_policy: PluginFailurePolicy::Reject,
                    client_key_ids: vec![],
                    account_group_ids: vec![],
                    provider_ids: vec![],
                    models: vec![],
                    event: None,
                    identity_bindings: vec![],
                }),
                has_model_router.then(|| PluginCapabilityBinding {
                    contribution: format!("{plugin_id}.modelRouter"),
                    stage: "routing".into(),
                    order: 0,
                    failure_policy: PluginFailurePolicy::Reject,
                    client_key_ids: vec![],
                    account_group_ids: vec![],
                    provider_ids: vec![],
                    models: vec![],
                    event: None,
                    identity_bindings: vec![],
                }),
                has_scheduler.then(|| PluginCapabilityBinding {
                    contribution: format!("{plugin_id}.scheduler"),
                    stage: "scheduling".into(),
                    order: 0,
                    failure_policy: PluginFailurePolicy::Reject,
                    client_key_ids: vec![],
                    account_group_ids: vec![],
                    provider_ids: vec![],
                    models: vec![],
                    event: None,
                    identity_bindings: vec![],
                }),
                frontend_authentication
                    .as_ref()
                    .map(|(principal, key_id, exclusive)| PluginCapabilityBinding {
                        contribution: format!("{plugin_id}.frontendAuthentication"),
                        stage: "authentication".into(),
                        order: 0,
                        failure_policy: if *exclusive {
                            PluginFailurePolicy::Reject
                        } else {
                            PluginFailurePolicy::Delegate
                        },
                        client_key_ids: vec![],
                        account_group_ids: vec![],
                        provider_ids: vec![],
                        models: vec![],
                        event: None,
                        identity_bindings: vec![PluginFrontendIdentityBinding {
                            principal: principal.clone(),
                            client_key_id: key_id.clone(),
                        }],
                    }),
                has_middleware.then(|| PluginCapabilityBinding {
                    contribution: format!("{plugin_id}.middleware"),
                    stage: if has_service {
                        "service".into()
                    } else if has_http {
                        "http".into()
                    } else {
                        "request".into()
                    },
                    order: 0,
                    failure_policy: PluginFailurePolicy::Reject,
                    client_key_ids: vec![],
                    account_group_ids: vec![],
                    provider_ids: vec![],
                    models: vec![],
                    event: None,
                    identity_bindings: vec![],
                }),
            ]
            .into_iter()
            .flatten()
            .collect(),
            revision: installed.config_revision,
        };
        store
            .save_instance(instance, installed.config_revision, &mutation)
            .await
            .unwrap();
    }

    pub async fn runtime(&self) -> (Arc<PluginRuntime>, gateway_core::CoreBundle) {
        self.runtime_with_limits(RpcLimits::default()).await
    }

    pub async fn runtime_with_limits(
        &self,
        limits: RpcLimits,
    ) -> (Arc<PluginRuntime>, gateway_core::CoreBundle) {
        self.runtime_with_providers(limits, super::native::provider_registry())
            .await
    }

    pub async fn runtime_with_providers(
        &self,
        limits: RpcLimits,
        providers: gateway_core::engine::provider::ProviderRegistry,
    ) -> (Arc<PluginRuntime>, gateway_core::CoreBundle) {
        let (runtime, core) = self.runtime_with_identity_port(limits, providers).await;
        runtime
            .bind_model_ports(
                &core.nested_model_execution_port(),
                &core.affinity_lookup_port(),
            )
            .unwrap();
        (runtime, core)
    }

    pub async fn runtime_with_identity_port(
        &self,
        limits: RpcLimits,
        providers: gateway_core::engine::provider::ProviderRegistry,
    ) -> (Arc<PluginRuntime>, gateway_core::CoreBundle) {
        let runtime = self.plugin_runtime_with_limits(limits);
        let core = gateway_core::prepare(
            self.store.core_ports(),
            providers,
            Some(runtime.clone()),
            Some(runtime.observer_registry()),
            Some(runtime.policy_registry()),
            Some(runtime.execution_registry()),
            Some(runtime.frontend_authentication_registry()),
        );
        runtime.bind_snapshots(&core.snapshots()).unwrap();
        let access = gateway_admin::initialize_plugin_accounts(
            super::native::admin_registry(),
            self.store.admin_ports().accounts(),
            core.snapshot_control(),
            None,
        );
        runtime.bind_account_ports(&access).unwrap();
        self.plugin_accounts
            .lock()
            .unwrap()
            .insert(Arc::as_ptr(&runtime) as usize, access);
        let core = core.activate().await.unwrap();
        runtime
            .bind_client_identity_port(&core.client_identity_port())
            .unwrap();
        (runtime, core)
    }

    pub async fn command_plane(
        &self,
    ) -> (Arc<PluginRuntime>, gateway_core::CoreCommandPlaneBundle) {
        let runtime = self.plugin_runtime();
        let core = gateway_core::prepare_command_plane(
            self.store.core_ports(),
            super::native::provider_registry(),
            Some(runtime.clone()),
            Some(runtime.observer_registry()),
            Some(runtime.policy_registry()),
            Some(runtime.execution_registry()),
        )
        .activate()
        .await
        .unwrap();
        runtime.bind_snapshots(&core.snapshots()).unwrap();
        runtime
            .bind_client_identity_port(&core.client_identity_port())
            .unwrap();
        runtime
            .bind_model_ports(
                &core.nested_model_execution_port(),
                &core.affinity_lookup_port(),
            )
            .unwrap();
        (runtime, core)
    }

    fn plugin_runtime(&self) -> Arc<PluginRuntime> {
        self.plugin_runtime_with_limits(RpcLimits::default())
    }

    fn plugin_runtime_with_limits(&self, rpc_limits: RpcLimits) -> Arc<PluginRuntime> {
        let ports = self.store.provider_ports();
        Arc::new(
            PluginRuntime::new(
                self.store.admin_ports().plugins(),
                self.store.admin_ports().plugin_state(),
                PluginRuntimeConfig {
                    shared_calls: true,
                    cache_directory: self.directory.path().join("cache"),
                    host_version: "1.0.0".parse().unwrap(),
                    package_limits: PackageLimits::default(),
                    rpc_limits,
                    restart_circuit: Default::default(),
                },
                Arc::new(gateway_host::outbound::HttpClient::new().unwrap()),
                Arc::new(gateway_host::process::ProcessSupervisor::new(
                    std::num::NonZeroUsize::new(128).unwrap(),
                )),
            )
            .with_provider_ports(
                ports.leases(),
                ports.session_affinity(),
                ports.cooldowns(),
                Default::default(),
            )
            .with_oauth_pending(ports.oauth_pending()),
        )
    }

    pub async fn bind_admin_accounts(
        &self,
        runtime: &Arc<PluginRuntime>,
        core: &gateway_core::CoreBundle,
    ) -> gateway_admin::AdminBundle {
        let unavailable = Arc::new(UnusedAdminRuntime);
        let access = self
            .plugin_accounts
            .lock()
            .unwrap()
            .remove(&(Arc::as_ptr(runtime) as usize))
            .expect("runtime account access");
        gateway_admin::initialize_with_plugin_accounts(
            AdminConfig {
                session_absolute_ttl_minutes: 30 * 24 * 60,
                session_ttl_minutes: 60,
                default_username: "plugin-test-admin".to_owned(),
                default_password: InitialAdminPassword::new("plugin-test-password"),
            },
            ClientConfig::default(),
            self.store.admin_ports(),
            gateway_admin::AdminRuntimePorts {
                upstream_info: None,
                timezone: Default::default(),
                service_middleware: {
                    let snapshots = core.snapshots();
                    let middleware = runtime.execution_registry();
                    std::sync::Arc::new(move || {
                        let snapshot = snapshots.snapshot_for_diagnostics()?;
                        middleware.middleware(snapshot.extensions()?)
                    })
                },
                plugin_preparation: runtime.clone(),
                plugin_management: runtime.clone(),
                published_snapshot: core.snapshots(),
                plugin_distribution: unavailable.clone(),
                plugin_inspector: Arc::new(PackageInspector::new(
                    PackageLimits::default(),
                    "1.0.0".parse().unwrap(),
                )),
                pricing_source: unavailable.clone(),
                providers: super::native::admin_registry(),
                snapshot: core.snapshot_control(),
                account_probe: core.account_probe(),
                proxy_probe: unavailable.clone(),
                client_distribution: unavailable.clone(),
                system: unavailable,
                relay_probe: None,
                client_key_verifier: core.client_key_verifier(),
            },
            access,
        )
        .await
        .unwrap()
    }

    pub fn release_plugin_accounts(&self, runtime: &Arc<PluginRuntime>) {
        self.plugin_accounts
            .lock()
            .unwrap()
            .remove(&(Arc::as_ptr(runtime) as usize))
            .expect("runtime account access");
    }

    pub async fn account(
        &self,
        proxy: Option<gateway_core::account::OutboundProxy>,
    ) -> gateway_core::account::ProviderAccountId {
        self.account_for("openai", proxy).await
    }

    pub async fn account_for(
        &self,
        provider: &str,
        proxy: Option<gateway_core::account::OutboundProxy>,
    ) -> gateway_core::account::ProviderAccountId {
        self.account_for_with_concurrency(provider, proxy, None)
            .await
    }

    pub async fn account_for_with_concurrency(
        &self,
        provider: &str,
        proxy: Option<gateway_core::account::OutboundProxy>,
        maximum_concurrency: Option<u32>,
    ) -> gateway_core::account::ProviderAccountId {
        use gateway_core::{
            account::{
                AccountConcurrencyLimit, AccountWeight, CredentialRevision, CredentialState,
                NewProviderAccount, PlaintextCredential, ProviderAccount, ProviderAccountId,
                QuotaState,
            },
            routing::ProviderKind,
        };
        let id = ProviderAccountId::new(format!("acct_{}", uuid::Uuid::new_v4().simple())).unwrap();
        let account = ProviderAccount::new(
            id.clone(),
            ProviderKind::new(provider).unwrap(),
            "native account".into(),
            None,
            "api_key".into(),
            CredentialRevision::new(1).unwrap(),
            None,
        )
        .with_outbound_proxy(proxy)
        .with_scheduling(
            maximum_concurrency.and_then(AccountConcurrencyLimit::new),
            AccountWeight::DEFAULT,
        )
        .with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        );
        self.store
            .provider_ports()
            .accounts()
            .create_account(NewProviderAccount {
                account,
                credential: PlaintextCredential::new(
                    json!({"key":"test-only"}).as_object().unwrap().clone(),
                ),
                model_access: None,
            })
            .await
            .unwrap();
        id
    }

    pub async fn create() -> Option<Self> {
        Self::create_with_store_mode(false).await
    }

    pub async fn create_command() -> Option<Self> {
        Self::create_with_store_mode(true).await
    }

    async fn create_with_store_mode(command_line: bool) -> Option<Self> {
        // 插件专用服务优先；CI 的标准测试服务同样通过随机 schema 隔离数据库
        let (database, redis) = if let Ok(database) = std::env::var("CPR_PLUGIN_TEST_DATABASE_URL")
        {
            (
                database,
                std::env::var("CPR_PLUGIN_TEST_REDIS_URL").expect("isolated plugin Redis URL"),
            )
        } else {
            let database = std::env::var("CPR_TEST_DATABASE_URL").ok();
            assert!(
                database.is_some() || std::env::var_os("CI").is_none(),
                "CI requires plugin or standard test services"
            );
            (
                database?,
                std::env::var("CPR_TEST_REDIS_URL").expect("isolated test Redis URL"),
            )
        };
        let schema = format!("cpr_plugin_{}", uuid::Uuid::new_v4().simple());
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&database)
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("create schema {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let mut database = url::Url::parse(&database).unwrap();
        database
            .query_pairs_mut()
            .append_pair("options", &format!("-csearch_path={schema}"));
        // 每个夹具独占 UUID schema，先并行建表，避免完整 DDL 争用数据库级迁移锁
        // 原 Store 初始化仍会加锁核验同一套迁移记录，保留生产启动屏障
        let migration_pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(database.as_str())
            .await
            .unwrap();
        let mut migrator = sqlx::migrate!("../../../migrations");
        migrator.set_locking(false);
        migrator.run(&migration_pool).await.unwrap();
        migration_pool.close().await;
        let connection = |mut url: url::Url| {
            let password = url.password().expect("test password").to_owned();
            url.set_password(None).unwrap();
            json!({"url":url.as_str(), "password":password})
        };
        let mut config: StoreConfig = serde_json::from_value(json!({
            "database":connection(database), "redis":connection(url::Url::parse(&redis).unwrap()),
        }))
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        config.resolve_and_validate(directory.path()).unwrap();
        let store = if command_line {
            gateway_store::initialize_command_line(config)
                .await
                .unwrap()
        } else {
            gateway_store::initialize(config).await.unwrap()
        };
        Some(Self {
            store,
            directory,
            admin,
            schema,
            plugin_accounts: std::sync::Mutex::new(BTreeMap::new()),
        })
    }

    pub async fn close(self) {
        drop(self.store);
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "drop schema {} cascade",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .unwrap();
        self.admin.close().await;
    }

    pub async fn audit_actor_refs(&self, action: &str) -> Vec<String> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select actor_ref from {}.admin_audit_events where action=$1 order by created_at",
            self.schema
        )))
        .bind(action)
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }

    pub async fn audit_requests(&self, action: &str) -> Vec<String> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select admin_request_id from {}.admin_audit_events where action = $1 order by created_at",
            self.schema
        )))
        .bind(action)
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }

    pub async fn assert_endpoint_charge(&self, key: &str) {
        let rows: Vec<(String, bool, bool, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select outcome, provider_account_ref is null and upstream_model_id is null,
                    cost_amount = 0.052, daily_used_usd = 3.052 and weekly_used_usd = 4.052
             from {0}.model_requests mr join {0}.client_api_key_budget_windows bw
             on mr.client_api_key_ref=bw.client_api_key_id where mr.client_api_key_ref=$1",
            self.schema
        )))
        .bind(key)
        .fetch_all(&self.admin)
        .await
        .unwrap();
        assert_eq!(rows, vec![("succeeded".into(), true, true, true)]);
    }

    pub async fn assert_upstream_accounting(&self, key: &str, account: &str) {
        let rows: Vec<(String, String, i32, i64, i64, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select outcome, provider_account_ref, attempt_count, input_tokens, output_tokens, cost_amount > 0 from {}.model_requests where client_api_key_ref=$1", self.schema,
        ))).bind(key).fetch_all(&self.admin).await.unwrap();
        assert_eq!(
            rows,
            vec![("succeeded".into(), account.into(), 1, 7, 2, true)]
        );
    }

    pub async fn bound_model_requests(&self, client_key_id: &str) -> Vec<(String, String)> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select request_kind, subagent_kind from {}.model_request_observations
             where client_api_key_ref = $1 order by started_at, id",
            self.schema
        )))
        .bind(client_key_id)
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }

    pub async fn wait_for_bound_model_requests(
        &self,
        client_key_id: &str,
        expected: usize,
    ) -> Vec<(String, String)> {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let requests = self.bound_model_requests(client_key_id).await;
                if requests.len() >= expected {
                    break requests;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    }
}

struct UnusedAdminRuntime;

#[async_trait]
impl PluginDistribution for UnusedAdminRuntime {
    fn validate_source(&self, _: &PluginUpdateSource) -> Result<(), AdminError> {
        Err(AdminError::unavailable("unused plugin distribution"))
    }

    fn validate_credential(&self, _: &SourceCredential) -> Result<(), AdminError> {
        Err(AdminError::unavailable("unused plugin distribution"))
    }

    async fn query_release(
        &self,
        _: GithubReleaseQuery,
        _: Vec<SourceCredential>,
        _: Option<gateway_admin::model::plugins::distribution::PluginDistributionEgress>,
    ) -> Result<PluginRelease, AdminError> {
        Err(AdminError::unavailable("unused plugin distribution"))
    }

    async fn download(
        &self,
        _: RemotePluginLocation,
        _: Vec<SourceCredential>,
        _: Option<gateway_admin::model::plugins::distribution::PluginDistributionEgress>,
    ) -> Result<DownloadedPlugin, AdminError> {
        Err(AdminError::unavailable("unused plugin distribution"))
    }
}

#[async_trait]
impl PricingSource for UnusedAdminRuntime {
    async fn fetch(
        &self,
        _: &gateway_admin::ports::pricing::PricingSourceScope,
    ) -> Result<gateway_admin::ports::pricing::ExternalPrices, AdminError> {
        Err(AdminError::unavailable("unused pricing source"))
    }
}

#[async_trait]
impl ProxyProbe for UnusedAdminRuntime {
    async fn test_target(
        &self,
        _: &gateway_core::account::OutboundProxy,
        _: &str,
    ) -> gateway_admin::model::proxies::TargetProbeResult {
        unreachable!()
    }

    async fn test(
        &self,
        _: gateway_admin::ports::proxy::ProbeRoute<'_>,
        _: bool,
    ) -> ProxyTestResult {
        panic!("unexpected proxy probe")
    }
}

#[async_trait]
impl ClientDistributionResolver for UnusedAdminRuntime {
    async fn resolve_codex_desktop_windows(&self, _: bool) -> CodexDesktopWindowsDownloads {
        CodexDesktopWindowsDownloads {
            resolved_at: chrono::Utc::now(),
            cached: false,
            warning: None,
            packages: Vec::new(),
        }
    }
}

#[async_trait]
impl SystemOperations for UnusedAdminRuntime {
    async fn version(&self) -> Result<SystemVersion, SystemOperationError> {
        Err(unused_system())
    }

    async fn update_detail(
        &self,
        _: gateway_admin::model::system::SystemUpdateCheck,
        _: Option<gateway_admin::model::system::SystemUpdateChannel>,
    ) -> Result<SystemUpdateDetail, SystemOperationError> {
        Err(unused_system())
    }

    fn update_events(&self) -> SystemUpdateEventStream {
        Box::pin(futures::stream::empty())
    }

    async fn perform_update(
        &self,
        _: Option<String>,
        _: Option<gateway_admin::model::system::SystemUpdateChannel>,
        _: Arc<dyn gateway_admin::ports::system::SystemUpdatePreflight>,
    ) -> Result<SystemOperationAccepted, SystemOperationError> {
        Err(unused_system())
    }

    async fn update_status(&self) -> Result<SystemUpdateStatus, SystemOperationError> {
        Err(unused_system())
    }

    async fn rollback(
        &self,
        _: Arc<dyn gateway_admin::ports::system::SystemUpdatePreflight>,
    ) -> Result<SystemOperationAccepted, SystemOperationError> {
        Err(unused_system())
    }

    async fn restart(
        &self,
        _preflight: Arc<dyn gateway_admin::ports::system::SystemRestartPreflight>,
    ) -> Result<SystemOperationAccepted, SystemOperationError> {
        Err(unused_system())
    }
}

fn unused_system() -> SystemOperationError {
    SystemOperationError::new(
        gateway_admin::ports::system::SystemOperationErrorKind::Internal,
        "unused system operation",
    )
}

pub fn mutation() -> MutationContext {
    MutationContext {
        actor: MutationActor::System,
        request_id: "plugin-host-account-test".into(),
    }
}
