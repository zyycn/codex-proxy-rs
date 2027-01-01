//! 多平台 AI 网关的数据面核心
//!
//! 本 crate 只描述协议与 Provider 无关的业务语义
//! HTTP、数据库、Redis、
//! 具体客户端协议和具体 Provider 都通过外层 adapter 接入

pub mod account;
pub mod concurrency;
pub mod diagnostics;
pub mod engine;
pub mod error;
pub mod event;
pub mod health;
pub mod identity;
pub mod lifecycle;
pub mod live;
pub mod metering;
pub mod middleware;
pub mod operation;
pub mod policy;
pub mod provider_ports;
pub mod routing;
pub mod runtime;
pub mod settings;
pub mod task;
pub mod time;
pub mod upstream;
pub mod validation;

use std::sync::Arc;
use std::time::SystemTime;

use engine::ExecutionStore;
use engine::admission::{
    ClientAdmissionPort, ClientAdmissionRecoveryPort, restore_client_admission_startup,
};
use engine::authentication::ClientIdentityPort;
use engine::continuation::NativeContinuationPort;
use engine::execution::{
    ClientApiKeyUsageSink, ClientKeyVerifier, DefaultExecutionService, ExecutionService,
};
use engine::nested::{AffinityLookupPort, NestedModelExecutionPort};
use engine::probe::AccountProbe;
use engine::provider::ProviderRegistry;
use health::HealthProbe;
use provider_ports::ProviderSessionAffinityPort;
use routing::snapshot::{RuntimeSnapshotCompiler, SnapshotStorePort};
use runtime::{
    RuntimeSnapshotHandle, RuntimeSnapshotPublisher, SnapshotControl, SnapshotSubscriptionPort,
};
use task::{WorkerContribution, WorkerDefinitionError};

/// Store 提供给数据面 Core 的封闭能力集合
#[derive(Clone)]
pub struct CoreStorePorts {
    outbound: routing::snapshot::AccountOutboundSnapshot,
    execution: Arc<dyn ExecutionStore>,
    diagnostics: Arc<dyn diagnostics::OperationalDiagnostics>,
    admissions: Arc<dyn ClientAdmissionPort>,
    admission_recovery: Arc<dyn ClientAdmissionRecoveryPort>,
    continuation: Arc<dyn NativeContinuationPort>,
    snapshots: Arc<dyn SnapshotStorePort>,
    require_current_revision: bool,
    snapshot_subscriptions: Arc<dyn SnapshotSubscriptionPort>,
    client_api_key_usage: Arc<dyn ClientApiKeyUsageSink>,
    budget: Option<Arc<dyn engine::budget::ClientBudgetPort>>,
    session_affinity: Option<Arc<dyn ProviderSessionAffinityPort>>,
    session_protection: Option<Arc<dyn engine::session_protection::SessionProtectionStore>>,
    client_retry: Option<Arc<dyn engine::client_retry::ClientRetryStore>>,
    account_error_protection: Option<Arc<dyn crate::provider_ports::ProviderCooldownPort>>,
}

impl CoreStorePorts {
    #[must_use]
    pub fn new(
        execution: Arc<dyn ExecutionStore>,
        (admissions, admission_recovery): (
            Arc<dyn ClientAdmissionPort>,
            Arc<dyn ClientAdmissionRecoveryPort>,
        ),
        continuation: Arc<dyn NativeContinuationPort>,
        (snapshots, snapshot_subscriptions): (
            Arc<dyn SnapshotStorePort>,
            Arc<dyn SnapshotSubscriptionPort>,
        ),
        client_api_key_usage: Arc<dyn ClientApiKeyUsageSink>,
        diagnostics: Arc<dyn diagnostics::OperationalDiagnostics>,
    ) -> Self {
        Self {
            outbound: Default::default(),
            execution,
            diagnostics,
            admissions,
            admission_recovery,
            continuation,
            snapshots,
            snapshot_subscriptions,
            require_current_revision: false,
            client_api_key_usage,
            budget: None,
            session_affinity: None,
            session_protection: None,
            client_retry: None,
            account_error_protection: None,
        }
    }

    #[must_use]
    pub fn account_outbound_policy(&self) -> account::AccountOutboundPolicy {
        self.outbound.policy()
    }

    /// 共享配置的部署在接收新身份、复用冻结身份及发布就绪前确认权威版本
    #[must_use]
    pub fn with_revision_confirmation(mut self, required: bool) -> Self {
        self.require_current_revision = required;
        self
    }

    #[must_use]
    pub fn with_budget(mut self, budget: Arc<dyn engine::budget::ClientBudgetPort>) -> Self {
        self.budget = Some(budget);
        self
    }

    #[must_use]
    pub fn with_account_error_protection(
        mut self,
        store: Arc<dyn crate::provider_ports::ProviderCooldownPort>,
    ) -> Self {
        self.account_error_protection = Some(store);
        self
    }

    #[must_use]
    pub fn with_session_protection(
        mut self,
        store: Arc<dyn engine::session_protection::SessionProtectionStore>,
    ) -> Self {
        self.session_protection = Some(store);
        self
    }

    #[must_use]
    pub fn with_client_retry_store(
        mut self,
        store: Arc<dyn engine::client_retry::ClientRetryStore>,
    ) -> Self {
        self.client_retry = Some(store);
        self
    }

    #[must_use]
    pub fn with_session_affinity(
        mut self,
        session_affinity: Arc<dyn ProviderSessionAffinityPort>,
    ) -> Self {
        self.session_affinity = Some(session_affinity);
        self
    }
}

pub struct CoreBundle {
    snapshots: RuntimeSnapshotHandle,
    execution: Arc<DefaultExecutionService>,
    client_key_verifier: Arc<dyn ClientKeyVerifier>,
    snapshot_control: Arc<dyn SnapshotControl>,
    account_probe: Arc<dyn AccountProbe>,
    client_identity: Arc<dyn ClientIdentityPort>,
    nested_model_execution: Arc<dyn NestedModelExecutionPort>,
    affinity_lookup: Arc<dyn AffinityLookupPort>,
    health_probes: Vec<Arc<dyn HealthProbe>>,
    worker_contributions: Vec<WorkerContribution>,
}

/// 已构造但尚未恢复准入或发现 Provider 目录的数据面启动对象
pub struct CoreStartup {
    ports: CoreStorePorts,
    providers: ProviderRegistry,
    request_observers: Option<engine::observation::RequestObserverExtensionIndex>,
    request_policies: Option<engine::policy::RequestPolicyExtensionIndex>,
    execution_extensions: Option<engine::extensions::ExecutionExtensionIndex>,
    frontend_authentication: Option<engine::authentication::FrontendAuthenticationExtensionIndex>,
    control: CoreControlPlaneStartup,
}

impl CoreStartup {
    #[must_use]
    pub fn snapshots(&self) -> RuntimeSnapshotHandle {
        self.control.snapshots()
    }

    #[must_use]
    pub fn snapshot_control(&self) -> Arc<dyn SnapshotControl> {
        self.control.snapshot_control()
    }

    /// 绑定组合根依赖后执行 fail-closed 准入恢复与首次目录发现
    pub async fn activate(self) -> Result<CoreBundle, CoreError> {
        restore_client_admission_startup(
            self.ports.execution.as_ref(),
            self.ports.admission_recovery.as_ref(),
            self.ports.admissions.as_ref(),
            SystemTime::now(),
        )
        .await
        .map_err(|_| CoreError::AdmissionRecoveryUnavailable)?;
        let control = self.control.activate().await?;
        let snapshots = control.snapshots;
        let publisher = control.publisher;
        let worker_contributions = publisher.worker_contributions()?;
        let mut service = build_execution_service(
            snapshots.clone(),
            &self.ports,
            self.providers,
            self.request_observers,
            self.request_policies,
            self.execution_extensions,
            self.frontend_authentication,
        );
        let mut health_probes: Vec<Arc<dyn HealthProbe>> = vec![Arc::new(snapshots.clone())];
        if self.ports.require_current_revision {
            service = service.with_snapshot_refresh(Arc::clone(&publisher), true);
            health_probes.push(publisher.clone());
        }
        let service = Arc::new(service);
        let execution = Arc::clone(&service);
        let client_key_verifier: Arc<dyn ClientKeyVerifier> = service.clone();
        let account_probe: Arc<dyn AccountProbe> = service.clone();
        let client_identity: Arc<dyn ClientIdentityPort> = service.clone();
        let nested_model_execution: Arc<dyn NestedModelExecutionPort> = service.clone();
        let affinity_lookup: Arc<dyn AffinityLookupPort> = service;
        let snapshot_control: Arc<dyn SnapshotControl> = publisher;
        Ok(CoreBundle {
            snapshots,
            execution,
            client_key_verifier,
            snapshot_control,
            account_probe,
            client_identity,
            nested_model_execution,
            affinity_lookup,
            health_probes,
            worker_contributions,
        })
    }
}

fn build_execution_service(
    snapshots: RuntimeSnapshotHandle,
    ports: &CoreStorePorts,
    providers: ProviderRegistry,
    request_observers: Option<engine::observation::RequestObserverExtensionIndex>,
    request_policies: Option<engine::policy::RequestPolicyExtensionIndex>,
    execution_extensions: Option<engine::extensions::ExecutionExtensionIndex>,
    frontend_authentication: Option<engine::authentication::FrontendAuthenticationExtensionIndex>,
) -> DefaultExecutionService {
    let mut service = DefaultExecutionService::new(
        snapshots,
        Arc::clone(&ports.execution),
        providers,
        Arc::clone(&ports.admissions),
        Arc::clone(&ports.continuation),
        Arc::clone(&ports.client_api_key_usage),
        Arc::clone(&ports.diagnostics),
    );
    if let Some(budget) = &ports.budget {
        service = service.with_budget(Arc::clone(budget));
    }
    if let Some(store) = &ports.account_error_protection {
        service = service.with_account_error_protection(Arc::clone(store));
    }
    if let Some(store) = &ports.session_protection {
        service = service.with_session_protection(Arc::clone(store));
    }
    if let Some(store) = &ports.client_retry {
        service = service.with_client_retry_store(Arc::clone(store));
    }
    if let Some(request_observers) = request_observers {
        service = service.with_request_observers(request_observers);
    }
    if let Some(request_policies) = request_policies {
        service = service.with_request_policies(request_policies);
    }
    if let Some(execution_extensions) = execution_extensions {
        service = service.with_execution_extensions(execution_extensions);
    }
    if let Some(frontend_authentication) = frontend_authentication {
        service = service.with_frontend_authentication(frontend_authentication);
    }
    if let Some(session_affinity) = &ports.session_affinity {
        service = service.with_session_affinity(Arc::clone(session_affinity));
    }
    service
}

impl CoreBundle {
    #[must_use]
    pub fn snapshots(&self) -> RuntimeSnapshotHandle {
        self.snapshots.clone()
    }
    #[must_use]
    pub fn execution_service(&self) -> Arc<dyn ExecutionService> {
        self.execution.clone()
    }

    /// 排空期间拒绝新执行，写入和在途续期仍由本进程持有
    pub async fn drain_executions(&self) {
        self.execution.drain_executions().await;
    }

    /// 由组合根在停止监听后、取消写入 Worker 前调用
    pub async fn shutdown_executions(&self) {
        self.execution.shutdown_executions().await;
    }

    #[must_use]
    pub fn client_key_verifier(&self) -> Arc<dyn ClientKeyVerifier> {
        Arc::clone(&self.client_key_verifier)
    }

    #[must_use]
    pub fn snapshot_control(&self) -> Arc<dyn SnapshotControl> {
        Arc::clone(&self.snapshot_control)
    }

    #[must_use]
    pub fn account_probe(&self) -> Arc<dyn AccountProbe> {
        Arc::clone(&self.account_probe)
    }

    #[must_use]
    pub fn client_identity_port(&self) -> Arc<dyn ClientIdentityPort> {
        Arc::clone(&self.client_identity)
    }

    #[must_use]
    pub fn nested_model_execution_port(&self) -> Arc<dyn NestedModelExecutionPort> {
        Arc::clone(&self.nested_model_execution)
    }

    #[must_use]
    pub fn affinity_lookup_port(&self) -> Arc<dyn AffinityLookupPort> {
        Arc::clone(&self.affinity_lookup)
    }

    #[must_use]
    pub fn health_probes(&self) -> Vec<Arc<dyn HealthProbe>> {
        self.health_probes.clone()
    }

    pub fn take_worker_contributions(&mut self) -> Vec<WorkerContribution> {
        std::mem::take(&mut self.worker_contributions)
    }
}

/// 首个快照与准入恢复均为监听前 fail-closed 屏障
pub async fn initialize(
    ports: CoreStorePorts,
    providers: ProviderRegistry,
    extensions: Option<Arc<dyn routing::extensions::ExtensionPreparationPort>>,
    request_observers: Option<engine::observation::RequestObserverExtensionIndex>,
    request_policies: Option<engine::policy::RequestPolicyExtensionIndex>,
    execution_extensions: Option<engine::extensions::ExecutionExtensionIndex>,
    frontend_authentication: Option<engine::authentication::FrontendAuthenticationExtensionIndex>,
) -> Result<CoreBundle, CoreError> {
    prepare(
        ports,
        providers,
        extensions,
        request_observers,
        request_policies,
        execution_extensions,
        frontend_authentication,
    )
    .activate()
    .await
}

/// 构造 Core 与快照发布能力；首次 Provider 目录发现延迟到 [`CoreStartup::activate`]
#[must_use]
pub fn prepare(
    ports: CoreStorePorts,
    providers: ProviderRegistry,
    extensions: Option<Arc<dyn routing::extensions::ExtensionPreparationPort>>,
    request_observers: Option<engine::observation::RequestObserverExtensionIndex>,
    request_policies: Option<engine::policy::RequestPolicyExtensionIndex>,
    execution_extensions: Option<engine::extensions::ExecutionExtensionIndex>,
    frontend_authentication: Option<engine::authentication::FrontendAuthenticationExtensionIndex>,
) -> CoreStartup {
    let catalogs = providers
        .clone()
        .with_execution_extensions(execution_extensions.clone());
    let control = prepare_control_plane(ports.clone(), catalogs, extensions);
    CoreStartup {
        ports,
        providers,
        request_observers,
        request_policies,
        execution_extensions,
        frontend_authentication,
        control,
    }
}

/// 管理命令只持有快照读写能力，不恢复数据面准入，也不启动执行/结算 Worker
pub struct CoreControlPlaneBundle {
    snapshots: RuntimeSnapshotHandle,
    publisher: Arc<RuntimeSnapshotPublisher>,
}

/// CLI/组合根可先绑定回调端口，再激活首次目录发现
pub struct CoreControlPlaneStartup {
    snapshots: RuntimeSnapshotHandle,
    publisher: Arc<RuntimeSnapshotPublisher>,
}

impl CoreControlPlaneStartup {
    #[must_use]
    pub fn snapshots(&self) -> RuntimeSnapshotHandle {
        self.snapshots.clone()
    }

    #[must_use]
    pub fn snapshot_control(&self) -> Arc<dyn SnapshotControl> {
        self.publisher.clone()
    }

    pub async fn activate(self) -> Result<CoreControlPlaneBundle, CoreError> {
        match self.publisher.refresh().await {
            Ok(_) => {}
            // 故障插件不能封锁管理修复入口；没有可用快照时数据面仍拒绝新请求
            Err(routing::snapshot::RuntimeSnapshotCompileError::ExtensionsUnavailable) => {}
            Err(_) => return Err(CoreError::SnapshotUnavailable),
        }
        Ok(CoreControlPlaneBundle {
            snapshots: self.snapshots,
            publisher: self.publisher,
        })
    }
}

impl CoreControlPlaneBundle {
    #[must_use]
    pub fn snapshots(&self) -> RuntimeSnapshotHandle {
        self.snapshots.clone()
    }

    #[must_use]
    pub fn snapshot_control(&self) -> Arc<dyn SnapshotControl> {
        self.publisher.clone()
    }
}

/// CLI 命令按需拥有嵌套模型执行与会话亲和查询端口，但不恢复网关启动时的准入租约，
/// 也不产生任何后台 Worker 定义
pub struct CoreCommandPlaneStartup {
    ports: CoreStorePorts,
    providers: ProviderRegistry,
    request_observers: Option<engine::observation::RequestObserverExtensionIndex>,
    request_policies: Option<engine::policy::RequestPolicyExtensionIndex>,
    execution_extensions: Option<engine::extensions::ExecutionExtensionIndex>,
    control: CoreControlPlaneStartup,
}

pub struct CoreCommandPlaneBundle {
    control: CoreControlPlaneBundle,
    account_probe: Arc<dyn AccountProbe>,
    client_identity: Arc<dyn ClientIdentityPort>,
    nested_model_execution: Arc<dyn NestedModelExecutionPort>,
    affinity_lookup: Arc<dyn AffinityLookupPort>,
}

impl CoreCommandPlaneStartup {
    #[must_use]
    pub fn snapshots(&self) -> RuntimeSnapshotHandle {
        self.control.snapshots()
    }

    #[must_use]
    pub fn snapshot_control(&self) -> Arc<dyn SnapshotControl> {
        self.control.snapshot_control()
    }

    pub async fn activate(self) -> Result<CoreCommandPlaneBundle, CoreError> {
        let control = self.control.activate().await?;
        let service = Arc::new(
            build_execution_service(
                control.snapshots.clone(),
                &self.ports,
                self.providers,
                self.request_observers,
                self.request_policies,
                self.execution_extensions,
                None,
            )
            .with_snapshot_refresh(
                Arc::clone(&control.publisher),
                self.ports.require_current_revision,
            ),
        );
        let account_probe: Arc<dyn AccountProbe> = service.clone();
        let client_identity: Arc<dyn ClientIdentityPort> = service.clone();
        let nested_model_execution: Arc<dyn NestedModelExecutionPort> = service.clone();
        let affinity_lookup: Arc<dyn AffinityLookupPort> = service;
        Ok(CoreCommandPlaneBundle {
            control,
            account_probe,
            client_identity,
            nested_model_execution,
            affinity_lookup,
        })
    }
}

impl CoreCommandPlaneBundle {
    #[must_use]
    pub fn account_probe(&self) -> Arc<dyn AccountProbe> {
        Arc::clone(&self.account_probe)
    }

    #[must_use]
    pub fn snapshots(&self) -> RuntimeSnapshotHandle {
        self.control.snapshots()
    }

    #[must_use]
    pub fn snapshot_control(&self) -> Arc<dyn SnapshotControl> {
        self.control.snapshot_control()
    }

    #[must_use]
    pub fn client_identity_port(&self) -> Arc<dyn ClientIdentityPort> {
        Arc::clone(&self.client_identity)
    }

    #[must_use]
    pub fn nested_model_execution_port(&self) -> Arc<dyn NestedModelExecutionPort> {
        Arc::clone(&self.nested_model_execution)
    }

    #[must_use]
    pub fn affinity_lookup_port(&self) -> Arc<dyn AffinityLookupPort> {
        Arc::clone(&self.affinity_lookup)
    }
}

/// 为单次 CLI 命令构造当前快照与窄执行端口；激活时不恢复全局准入状态
#[must_use]
pub fn prepare_command_plane(
    ports: CoreStorePorts,
    providers: ProviderRegistry,
    extensions: Option<Arc<dyn routing::extensions::ExtensionPreparationPort>>,
    request_observers: Option<engine::observation::RequestObserverExtensionIndex>,
    request_policies: Option<engine::policy::RequestPolicyExtensionIndex>,
    execution_extensions: Option<engine::extensions::ExecutionExtensionIndex>,
) -> CoreCommandPlaneStartup {
    let catalogs = providers
        .clone()
        .with_execution_extensions(execution_extensions.clone());
    let control = prepare_control_plane(ports.clone(), catalogs, extensions);
    CoreCommandPlaneStartup {
        ports,
        providers,
        request_observers,
        request_policies,
        execution_extensions,
        control,
    }
}

/// 仅构造管理命令所需快照能力，不恢复准入、不发现目录且不启动 Worker
#[must_use]
pub fn prepare_control_plane(
    ports: CoreStorePorts,
    providers: ProviderRegistry,
    extensions: Option<Arc<dyn routing::extensions::ExtensionPreparationPort>>,
) -> CoreControlPlaneStartup {
    let privacy_compiler = providers.privacy_compiler.clone();
    let mut compiler = RuntimeSnapshotCompiler::new(ports.snapshots, Arc::new(providers));
    compiler.outbound = ports.outbound;
    if let Some(privacy) = privacy_compiler {
        compiler = compiler.with_privacy_compiler(privacy);
    }
    if let Some(extensions) = extensions {
        compiler = compiler.with_extensions(extensions);
    }
    let compiler = Arc::new(compiler);
    let snapshots = RuntimeSnapshotHandle::default();
    let mut publisher =
        RuntimeSnapshotPublisher::new(compiler, snapshots.clone(), ports.snapshot_subscriptions);
    if let Some(store) = ports.account_error_protection {
        publisher = publisher.with_account_error_protection(store);
    }
    let publisher = Arc::new(publisher);
    CoreControlPlaneStartup {
        snapshots,
        publisher,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("initial runtime snapshot is unavailable")]
    SnapshotUnavailable,
    #[error("client admission startup recovery is unavailable")]
    AdmissionRecoveryUnavailable,
    #[error(transparent)]
    WorkerDefinition(#[from] WorkerDefinitionError),
}
