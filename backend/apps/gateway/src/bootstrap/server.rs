//! 服务模式完成全部组装后交给 Host 监听，并在停止监听与 Worker 收尾后关闭插件

use std::time::Duration;

use gateway_core::task::{WorkerContribution, WorkerDisabledReason, WorkerKind};
use gateway_host::ConfigError;

use super::{
    BootstrapError, GatewayConfig,
    plugins::{ManagementPorts, or_shutdown, prepare_plugins, service_middleware},
    startup::{Environment, Mode, Providers},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    All,
    Gateway,
    Worker,
}

impl Role {
    fn runs(self, kind: WorkerKind) -> bool {
        match kind {
            WorkerKind::SharedCacheSync => self != Self::All,
            WorkerKind::ProviderRuntime
            | WorkerKind::RuntimeSnapshotReconciliation
            | WorkerKind::RuntimeChangeSubscription
            | WorkerKind::OpsFlush => true,
            WorkerKind::AccountImport => self != Self::Worker,
            WorkerKind::OAuthRefresh
            | WorkerKind::QuotaCatalogHealth
            | WorkerKind::StaleModelRequestRecovery
            | WorkerKind::RequestAnalytics
            | WorkerKind::Retention
            | WorkerKind::Backup
            | WorkerKind::AccountFreezeRecovery
            | WorkerKind::ResetCreditAutomation => self != Self::Gateway,
        }
    }

    fn drain_duration(self) -> Result<Duration, ConfigError> {
        let invalid = ConfigError::InvalidEnvironment("CPR_DRAIN_SECONDS");
        let seconds = match std::env::var("CPR_DRAIN_SECONDS") {
            Ok(value) => value.parse::<u32>().map_err(|_| invalid)?,
            Err(std::env::VarError::NotPresent) if self == Self::All => 0,
            Err(std::env::VarError::NotPresent) => 60,
            Err(_) => return Err(invalid),
        };
        Ok(Duration::from_secs(seconds.into()))
    }
}

fn check_failure(error: &BootstrapError) -> BootstrapError {
    use gateway_store::{StoreBackend, StoreError};
    let code = match error {
        BootstrapError::Store(StoreError::NotFound {
            entity: "coordination marker",
            ..
        }) => 41,
        BootstrapError::Store(StoreError::Conflict {
            entity: "coordination marker",
            ..
        }) => 42,
        BootstrapError::Store(StoreError::InvalidData {
            entity: "cluster identity",
            ..
        }) => 43,
        BootstrapError::Store(StoreError::Unavailable {
            backend: StoreBackend::PostgreSql,
            ..
        }) => 44,
        BootstrapError::Store(
            store @ StoreError::Unavailable {
                backend: StoreBackend::Redis,
                ..
            },
        ) => store.redis_startup_code(),
        _ => 46,
    };
    BootstrapError::ClusterCheck(code)
}

/// 在任何写操作前确认角色与共享部署配置一致
fn configure(role: Role) -> Result<(GatewayConfig, Duration), BootstrapError> {
    if gateway_store::cluster_id()?.is_some() != (role != Role::All) {
        return Err(ConfigError::InvalidEnvironment("CPR_CLUSTER_ID").into());
    }
    let drain_duration = role.drain_duration()?;
    let mut config = gateway_host::load_config::<GatewayConfig>()?;
    let verify = std::env::var_os("CPR_VERIFY_CLUSTER");
    if let Some(value) = &verify {
        if role != Role::Gateway
            || value != "1"
            || std::env::var_os("CPR_RECOVER_EMPTY_REDIS").is_some()
        {
            return Err(ConfigError::InvalidEnvironment("CPR_VERIFY_CLUSTER").into());
        }
        config.store.require_existing_cluster();
    } else if let Some(value) = std::env::var_os("CPR_RECOVER_EMPTY_REDIS") {
        let invalid = || ConfigError::InvalidEnvironment("CPR_RECOVER_EMPTY_REDIS");
        if role != Role::Gateway {
            return Err(invalid().into());
        }
        config
            .store
            .arm_empty_redis_recovery(value.to_str().ok_or_else(invalid)?)?;
    }
    Ok((config, drain_duration))
}

pub async fn run(role: Role) -> Result<(), BootstrapError> {
    let verify = std::env::var_os("CPR_VERIFY_CLUSTER").is_some();
    let (config, drain_duration) = configure(role).map_err(|error| {
        if verify {
            BootstrapError::ClusterCheck(47)
        } else {
            error
        }
    })?;
    let environment = Environment::initialize(config.host, config.store, Mode::Server(role))
        .await
        .map_err(|error| if verify { check_failure(&error) } else { error })?;
    let mut providers = Providers::initialize(config.openai, &environment, Some(role)).await?;
    let Environment {
        host,
        mut store,
        timezone,
        plugin_config,
        plugin_http,
    } = environment;
    let plugin_inspector = std::sync::Arc::new(gateway_plugin_runtime::PackageInspector::new(
        plugin_config.package_limits,
        plugin_config.host_version.clone(),
    ));
    let plugin_runtime = prepare_plugins(&store, plugin_config, plugin_http.clone());
    let core = gateway_core::prepare(
        store.core_ports(),
        providers.core,
        Some(plugin_runtime.clone()),
        Some(plugin_runtime.observer_registry()),
        Some(plugin_runtime.policy_registry()),
        Some(plugin_runtime.execution_registry()),
        Some(plugin_runtime.frontend_authentication_registry()),
    );
    or_shutdown!(
        plugin_runtime,
        plugin_runtime.bind_snapshots(&core.snapshots())
    );
    let management = ManagementPorts::new(
        &store,
        providers.admin.clone(),
        core.snapshot_control(),
        providers.peer.service(),
    );
    or_shutdown!(plugin_runtime, management.bind(&plugin_runtime));
    let mut core = or_shutdown!(plugin_runtime, core.activate().await);
    or_shutdown!(
        plugin_runtime,
        plugin_runtime.bind_client_identity_port(&core.client_identity_port())
    );
    let nested_models = core.nested_model_execution_port();
    let affinity_lookup = core.affinity_lookup_port();
    or_shutdown!(
        plugin_runtime,
        plugin_runtime.bind_model_ports(&nested_models, &affinity_lookup)
    );
    host.report_startup_ready("Core");
    let plugin_distribution = std::sync::Arc::new(or_shutdown!(
        plugin_runtime,
        gateway_host::plugin_distribution::HttpPluginDistribution::new(plugin_http)
    ));
    let mut admin = or_shutdown!(
        plugin_runtime,
        gateway_admin::initialize_with_plugin_accounts(
            config.admin,
            config.client,
            store.admin_ports(),
            gateway_admin::AdminRuntimePorts {
                upstream_info: Some(providers.peer.service()),
                timezone,
                service_middleware: service_middleware(core.snapshots(), &plugin_runtime),
                providers: providers.admin.clone(),
                plugin_preparation: plugin_runtime.clone(),
                plugin_management: plugin_runtime.clone(),
                published_snapshot: core.snapshots(),
                plugin_inspector,
                plugin_distribution,
                pricing_source: std::sync::Arc::new(gateway_host::pricing::ModelsDevPricing),
                snapshot: core.snapshot_control(),
                account_probe: core.account_probe(),
                proxy_probe: host.proxy_probe(provider_openai::build_reqwest_client_with_custom_ca),
                client_distribution: host.client_distribution_resolver(),
                system: host.system_operations(),
                relay_probe: providers.relay.clone().map(|relay| relay as _),
                client_key_verifier: core.client_key_verifier(),
            },
            management.accounts.clone(),
        )
        .await
    );
    if role != Role::Worker {
        let official_files = host.official_plugin_release_files();
        let official_identity = host.official_plugin_release_identity();
        let official_import = or_shutdown!(
            plugin_runtime,
            admin
                .services()
                .plugins()
                .import_official_release(
                    official_files.as_ref(),
                    &official_identity,
                    &gateway_admin::model::MutationContext {
                        actor: gateway_admin::model::MutationActor::System,
                        request_id: "startup-official-plugin-import".to_owned(),
                    },
                )
                .await
        );
        if official_import.artifacts > 0 {
            host.report_startup_ready("Official plugins");
        }
    }
    host.report_startup_ready("Admin");

    let mut probes = store.health_probes();
    probes.extend(core.health_probes());
    probes.push(host.logging_health_probe());
    let mut plan = store.take_worker_contributions();
    plan.extend(core.take_worker_contributions());
    plan.extend(admin.take_worker_contributions());
    plan.extend(providers.workers);
    plan.extend(providers.peer.take_worker_contributions());
    plan.retain(|worker| role.runs(worker.kind()));
    for kind in WorkerKind::ALL.into_iter().filter(|&kind| !role.runs(kind)) {
        plan.push(WorkerContribution::Disabled {
            kind,
            reason: WorkerDisabledReason::OtherRole(kind),
        });
    }
    if role != Role::Gateway {
        let analytics_worker = or_shutdown!(
            plugin_runtime,
            store.request_analytics_worker(std::sync::Arc::new(
                gateway_admin::ProviderUsageBillingProjector::new(providers.admin),
            ))
        );
        plan.push(analytics_worker);
        plan.push(or_shutdown!(
            plugin_runtime,
            gateway_host::retention::worker(store.retention())
        ));
        plan.push(or_shutdown!(
            plugin_runtime,
            plugin_runtime.maintenance_worker(
                core.snapshots(),
                (role == Role::Worker)
                    .then(|| host.scoped_leases(store.worker_leader_lease(), store.diagnostics())),
            )
        ));
    }
    if let Some(relay) = providers.relay {
        plan.push(or_shutdown!(
            plugin_runtime,
            relay.heartbeat(probes.clone())
        ));
    }

    let peer_node = or_shutdown!(plugin_runtime, store.peer_routing_id().await);
    let api = or_shutdown!(
        plugin_runtime,
        gateway_api::initialize(
            peer_node,
            config.api,
            core.execution_service(),
            admin.services(),
            probes.clone(),
            host.worker_health(),
            host.connection_lifecycle(),
            store.diagnostics(),
        )
    )
    .with_middleware({
        let snapshots = core.snapshots();
        let middleware = plugin_runtime.execution_registry();
        move |snapshot| {
            if let Some(snapshot) = snapshot {
                return middleware.middleware(snapshot.extensions()?);
            }
            // 数据面未就绪时，管理与诊断路由仍可使用发布候选中的插件
            let diagnostic = snapshots.snapshot_for_diagnostics()?;
            middleware.middleware(diagnostic.extensions()?)
        }
    });
    // 包括 Worker 上的维护插件，内部子调用都经过同一 HTTP 链
    // Runtime 只保存弱引用，组合根将调度器持有到插件退出
    let http_dispatcher = api.dispatcher();
    or_shutdown!(plugin_runtime, plugin_runtime.bind_http(&http_dispatcher));
    let router = if role == Role::Worker {
        gateway_api::worker_router(
            probes,
            host.worker_health(),
            host.connection_lifecycle(),
            store.diagnostics(),
        )
    } else {
        api.router()
    };
    host.report_startup_ready("API");

    or_shutdown!(
        plugin_runtime,
        plugin_runtime.bind_services(&admin.services().public_services())
    );
    or_shutdown!(
        plugin_runtime,
        plugin_runtime.bind_usage_queries(&admin.services().usage_data())
    );

    or_shutdown!(
        plugin_runtime,
        host.start_workers(plan, store.worker_leader_lease(), store.diagnostics())
    );
    host.report_startup_ready("Workers");
    let served = host
        .serve(
            router,
            drain_duration,
            core.drain_executions(),
            core.shutdown_executions(),
        )
        .await;
    plugin_runtime.shutdown().await;
    Ok(served?)
}
