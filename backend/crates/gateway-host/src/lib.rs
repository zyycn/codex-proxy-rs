//! 网关进程与操作系统能力：配置发现、日志、任务、自更新与 serve/drain

pub mod client_distribution;
mod command_line;
pub mod config;
mod logging;
pub mod official_plugins;
pub mod outbound;
pub mod peer;
pub mod plugin_distribution;
pub mod pricing;
pub mod process;
pub mod proxy_probe;
pub mod retention;
pub mod serve;
mod socket_relay;
pub use socket_relay::SocketRelay;
pub mod system_update;
pub mod workers;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use gateway_admin::ports::{
    client_distribution::ClientDistributionResolver, plugin_release::OfficialPluginReleaseFiles,
    system::SystemOperations,
};
use gateway_core::health::{HealthProbe, WorkerHealthSource};
use gateway_core::lifecycle::CancellationToken;
use gateway_core::lifecycle::ConnectionLifecycle;
use gateway_core::task::{WorkerContribution, WorkerLeaderLeasePort};

pub use config::{HostConfig, LoadableConfig, load_config};

/// Host 配置加载与各能力配置校验共用的脱敏错误
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("配置文件 {path} 的字段 {field:?} 不合法")]
    InvalidValue {
        path: std::path::PathBuf,
        field: String,
    },
    #[error("current directory is unavailable")]
    CurrentDirectory,
    #[error("deploy/config.yaml was not found")]
    ConfigFileNotFound,
    #[error("configuration path is invalid")]
    InvalidConfigPath,
    #[error("configuration document is invalid: {path}")]
    InvalidDocument { path: std::path::PathBuf },
    #[error("配置文件 {path} 缺少必填字段 {field:?}")]
    MissingField {
        path: std::path::PathBuf,
        field: String,
    },
    #[error("configuration field is invalid: {0}")]
    InvalidField(&'static str),
    #[error("environment variable is invalid: {0}")]
    InvalidEnvironment(&'static str),
}

use self::client_distribution::RgAdguardClientDistribution;
use self::logging::{LogGuard, initialize_logging};
use self::serve::{ConnectionTracker, serve_router};
use self::system_update::ProcessSystemOperations;
use self::workers::WorkerSupervisor;

/// Host 初始化的能力集；字段全部私有，不暴露内部监督器或进程状态
pub struct HostBundle {
    config: HostConfig,
    log_guard: LogGuard,
    cancellation: CancellationToken,
    connections: Arc<ConnectionTracker>,
    workers: WorkerSupervisor,
    system: Arc<ProcessSystemOperations>,
    client_distribution: Arc<RgAdguardClientDistribution>,
    official_plugins: Arc<official_plugins::FileOfficialPluginRelease>,
    // 按字段顺序在 log_guard 排空写入和归档之后释放命令的日志目录锁
    command: Option<command_line::Guard>,
}

/// 在启动其他包之前初始化进程级能力
pub async fn initialize(config: HostConfig) -> Result<HostBundle, HostError> {
    initialize_with_signals(config, CancellationToken::new(), CancellationToken::new())
}

fn initialize_with_signals(
    config: HostConfig,
    cancellation: CancellationToken,
    connection_cancellation: CancellationToken,
) -> Result<HostBundle, HostError> {
    let official_plugins = Arc::new(official_plugins::FileOfficialPluginRelease::new(
        config
            .system_update
            .official_plugins_dir()
            .map_err(|_| HostError::OfficialPluginRelease)?,
    ));
    let log_guard = initialize_logging(&config.logging, config.timezone)?;
    let connections = Arc::new(ConnectionTracker::new(connection_cancellation));
    // 在途执行收到取消后仍需写入终态，Worker 使用独立信号延后关闭
    let workers = WorkerSupervisor::new(CancellationToken::new());
    let mut system =
        ProcessSystemOperations::new(cancellation.clone(), config.system_update.clone());
    system.log_metrics = log_guard.metrics_source();
    let client_distribution = Arc::new(RgAdguardClientDistribution::new());
    Ok(HostBundle {
        config,
        log_guard,
        cancellation,
        connections,
        workers,
        system: Arc::new(system),
        client_distribution,
        official_plugins,
        command: None,
    })
}

/// CLI 的 stdout/stderr 属于命令结果；宿主诊断只保留已配置的文件日志
pub async fn initialize_command_line(mut config: HostConfig) -> Result<HostBundle, HostError> {
    let log_lock =
        command_line::prepare_logging(&mut config.logging).map_err(logging::LogError::Io)?;
    // CLI 不经过 serve 排空，命令和连接必须同步观察到终止信号
    let cancellation = CancellationToken::new();
    let mut host = initialize_with_signals(config, cancellation.clone(), cancellation)?;
    host.command = Some(command_line::Guard::start(host.cancellation(), log_lock));
    Ok(host)
}

impl HostBundle {
    /// 宿主配置解析后的运行数据目录，供需要磁盘空间的内置服务使用。
    pub fn runtime_data_dir(&self) -> &std::path::Path {
        self.config.runtime_data_dir()
    }

    /// 向启动控制台报告一个组装阶段已就绪
    pub fn report_startup_ready(&self, service: &'static str) {
        tracing::info!(target: "gateway_startup", service, "服务启动正常");
    }

    #[must_use]
    pub fn cancellation(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    #[must_use]
    pub fn instance_id(&self) -> &str {
        self.system.instance_id()
    }

    #[must_use]
    pub fn system_operations(&self) -> Arc<dyn SystemOperations> {
        self.system.clone()
    }

    #[must_use]
    /// 返回惰性下载解析能力；网络请求只会在管理 API 调用时发生
    pub fn client_distribution_resolver(&self) -> Arc<dyn ClientDistributionResolver> {
        self.client_distribution.clone()
    }

    /// 返回与当前可执行文件一同部署的只读官方插件发行目录
    #[must_use]
    pub fn official_plugin_release_files(&self) -> Arc<dyn OfficialPluginReleaseFiles> {
        self.official_plugins.clone()
    }

    /// 身份来自构建脚本写入二进制的常量，不采信运行时配置或环境覆盖
    #[must_use]
    pub fn official_plugin_release_identity(
        &self,
    ) -> gateway_admin::model::plugins::official::OfficialPluginReleaseIdentity {
        gateway_admin::model::plugins::official::OfficialPluginReleaseIdentity {
            gateway_version: env!("CPR_VERSION").to_owned(),
            gateway_git_sha: env!("CPR_GIT_SHA").to_owned(),
        }
    }

    #[must_use]
    pub fn proxy_probe<E>(
        &self,
        build_client: impl Fn(reqwest::ClientBuilder) -> Result<reqwest::Client, E>
        + Send
        + Sync
        + 'static,
    ) -> Arc<dyn gateway_admin::ports::proxy::ProxyProbe> {
        Arc::new(proxy_probe::HttpProxyProbe::default().with_client_builder(build_client))
    }

    #[must_use]
    pub fn connection_lifecycle(&self) -> Arc<dyn ConnectionLifecycle> {
        self.connections.clone()
    }

    /// 报告文件日志写入或归档失败，避免将缺失日志误报为完整
    #[must_use]
    pub fn logging_health_probe(&self) -> Arc<dyn HealthProbe> {
        self.log_guard.health_probe()
    }

    #[must_use]
    pub fn worker_health(&self) -> Arc<dyn WorkerHealthSource> {
        self.workers.health_source()
    }

    pub fn scoped_leases(
        &self,
        leases: Arc<dyn WorkerLeaderLeasePort>,
        diagnostics: Arc<dyn gateway_core::diagnostics::OperationalDiagnostics>,
    ) -> workers::ScopedLeases {
        self.workers.scoped_leases(leases, diagnostics)
    }

    pub fn start_workers(
        &self,
        plan: Vec<WorkerContribution>,
        lease: Arc<dyn WorkerLeaderLeasePort>,
        diagnostics: Arc<dyn gateway_core::diagnostics::OperationalDiagnostics>,
    ) -> Result<(), HostError> {
        self.system.set_diagnostics(Arc::clone(&diagnostics));
        self.workers.start(plan, lease, diagnostics)?;
        Ok(())
    }

    /// 先撤销就绪并排空，超时后取消执行，最后交接终态并关闭写入
    pub async fn serve(
        self,
        router: Router,
        drain_duration: Duration,
        drain_executions: impl Future<Output = ()>,
        shutdown_executions: impl Future<Output = ()>,
    ) -> Result<(), HostError> {
        let result = serve_router(
            router,
            &self.config.listen.host,
            self.config.listen.port,
            self.cancellation.clone(),
            Arc::clone(&self.connections),
            async {
                let drain = async {
                    tokio::join!(
                        drain_executions,
                        self.connections.drained(),
                        self.workers.drain()
                    );
                };
                if tokio::time::timeout(drain_duration, drain).await.is_err()
                    && !drain_duration.is_zero()
                {
                    tracing::warn!(target: "gateway_shutdown", "排空超时，取消剩余执行");
                }
            },
        )
        .await;
        self.cancellation.cancel();
        self.connections.begin_draining();
        self.connections.cancellation().cancel();
        let budget = self.config.worker_shutdown_timeout();
        let started = tokio::time::Instant::now();
        // 下游阻塞或执行清理卡住时，至少保留一半预算给队列落盘和租约清理
        let handoff = (budget / 2).min(Duration::from_secs(2));
        if tokio::time::timeout(handoff, shutdown_executions)
            .await
            .is_err()
        {
            tracing::warn!(target: "gateway_shutdown", "请求收尾超时，继续关闭后台任务");
        }
        self.workers
            .shutdown(budget.saturating_sub(started.elapsed()))
            .await;
        match &result {
            Ok(()) => {
                tracing::info!(target: "gateway_shutdown", pid = std::process::id(), "HTTP 监听已关闭，后台任务已结束")
            }
            Err(error) => {
                tracing::error!(target: "gateway_shutdown", pid = std::process::id(), %error, "HTTP 服务异常停止，后台任务已清理")
            }
        }
        result?;
        Ok(())
    }
}

impl Drop for HostBundle {
    fn drop(&mut self) {
        // CLI、启动失败和 serve future 被丢弃也要通知公共能力停止
        // WorkerSupervisor 自己负责取消并终止剩余任务
        self.cancellation.cancel();
        self.connections.begin_draining();
        self.connections.cancellation().cancel();
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Logging(#[from] logging::LogError),
    #[error(transparent)]
    Workers(#[from] workers::WorkerStartError),
    #[error(transparent)]
    Serve(#[from] serve::ServeError),
    #[error("官方插件发行目录不可用")]
    OfficialPluginRelease,
}
