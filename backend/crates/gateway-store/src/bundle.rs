//! 完成连接、迁移与 hydration 的 Store 能力集合与启动屏障

use gateway_core::account::ProviderAccountStore;
use gateway_core::provider_ports::ProviderCooldownPort;

use super::*;

/// 已完成连接、迁移与 hydration 的 Store 能力集合
pub struct StoreBundle {
    pub socket_directory: Option<Arc<dyn gateway_core::upstream::SocketDirectory>>,
    pool: sqlx::PgPool,
    diagnostics: Arc<dyn gateway_core::diagnostics::OperationalDiagnostics>,
    admin_ports: AdminStorePorts,
    core_ports: CoreStorePorts,
    provider_ports: ProviderStorePorts,
    retention: Arc<dyn gateway_admin::ports::retention::RetentionStore>,
    worker_leader_lease: Arc<dyn WorkerLeaderLeasePort>,
    health_probes: Vec<Arc<dyn HealthProbe>>,
    worker_contributions: Vec<WorkerContribution>,
    command_writers: Option<CommandStoreWriters>,
    command_drain: Option<CommandStoreDrain>,
    analytics: postgres::PgRequestAnalyticsRepository,
}

impl StoreBundle {
    /// 只在启动 HTTP 服务时读取部署标记，命令行只读模式不依赖新迁移
    pub async fn peer_routing_id(&self) -> StoreResult<uuid::Uuid> {
        sqlx::query_scalar("select peer_routing_id from runtime_settings where id = 1")
            .fetch_one(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("load peer routing identity", source))
    }

    #[must_use]
    pub fn diagnostics(&self) -> Arc<dyn gateway_core::diagnostics::OperationalDiagnostics> {
        self.diagnostics.clone()
    }

    #[must_use]
    pub fn admin_ports(&self) -> AdminStorePorts {
        self.admin_ports.clone()
    }

    #[must_use]
    pub fn core_ports(&self) -> CoreStorePorts {
        self.core_ports.clone()
    }

    #[must_use]
    pub fn provider_ports(&self) -> ProviderStorePorts {
        self.provider_ports.clone()
    }

    #[must_use]
    pub fn retention(&self) -> Arc<dyn gateway_admin::ports::retention::RetentionStore> {
        Arc::clone(&self.retention)
    }

    #[must_use]
    pub fn worker_leader_lease(&self) -> Arc<dyn WorkerLeaderLeasePort> {
        Arc::clone(&self.worker_leader_lease)
    }

    #[must_use]
    pub fn health_probes(&self) -> Vec<Arc<dyn HealthProbe>> {
        self.health_probes.clone()
    }

    /// Provider 计价规则在应用组装阶段注入，Store 只负责持久化投影
    pub fn request_analytics_worker(
        &self,
        projector: Arc<dyn gateway_admin::ports::store::UsageBillingProjector>,
    ) -> StoreResult<WorkerContribution> {
        request_analytics_worker(self.analytics.clone().with_billing_projector(projector))
    }

    pub fn take_worker_contributions(&mut self) -> Vec<WorkerContribution> {
        std::mem::take(&mut self.worker_contributions)
    }

    /// 在插件命令真正执行前启动写泵，集群模式仅续租本进程的活跃计费登记
    pub fn start_command_line_writes(&mut self) -> Result<(), CommandStoreDrainError> {
        if self.command_drain.is_some() {
            return Err(CommandStoreDrainError);
        }
        let writers = self.command_writers.take().ok_or(CommandStoreDrainError)?;
        self.command_drain = Some(writers.start());
        Ok(())
    }

    /// 命令成功、失败或取消后有界排空账本、Key 使用与准入释放
    pub async fn shutdown_command_line_writes(&mut self) -> Result<(), CommandStoreDrainError> {
        match self.command_drain.take() {
            Some(drain) => drain.shutdown().await,
            None if self.command_writers.is_some() => Ok(()),
            None => Err(CommandStoreDrainError),
        }
    }
}

#[derive(Clone, Copy)]
enum StoreMode {
    Runtime,
    CommandLine,
}

/// 在返回 Bundle 前完成全部 Store 启动屏障
pub async fn initialize(config: StoreConfig) -> StoreResult<StoreBundle> {
    connect(config, false, StoreMode::Runtime).await
}

/// CLI 命令使用同一有界写队列，但不贡献恢复、保留、leader 或维护 Worker
pub async fn initialize_command_line(config: StoreConfig) -> StoreResult<StoreBundle> {
    connect(config, false, StoreMode::CommandLine).await
}

/// 读取现有安装描述，不迁移数据库；该 Bundle 的 PostgreSQL 连接默认只读
pub async fn initialize_read_only(config: StoreConfig) -> StoreResult<StoreBundle> {
    connect(config, true, StoreMode::Runtime).await
}

async fn connect(
    mut config: StoreConfig,
    read_only: bool,
    mode: StoreMode,
) -> StoreResult<StoreBundle> {
    config.validate_resolved()?;
    let instance = config
        .instance_id
        .take()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let instance_id = instance.as_str();
    let cluster = crate::cluster_id()?;
    let cluster_id = cluster.as_deref();
    let cluster_instance = cluster_id.map(|_| instance_id);
    let database_url = config.database_url()?;
    let pool = if read_only {
        postgres::connect_read_only(&database_url, config.pool).await?
    } else if cluster_id.is_some() {
        postgres::connect_verified(&database_url, config.pool).await?
    } else {
        postgres::connect_and_migrate(&database_url, config.pool).await?
    };
    let observability_query_budget = postgres::ObservabilityQueryBudget::try_new(
        config.pool.observability_max_connections(),
        config.pool.acquire_timeout(),
        config.pool.observability_timeout(),
    )?;
    let redis_client = ::redis::Client::open(config.redis_url()?)
        .map_err(|source| redis_unavailable("create Redis client", source))?;
    let redis_connection = redis_client
        .get_connection_manager()
        .await
        .map_err(|source| redis_unavailable("connect Redis manager", source))?;

    let (namespace, marker) = crate::cluster::namespace(
        cluster_id,
        &pool,
        &redis_connection,
        config.timezone,
        read_only,
    )
    .await?;
    let redis_namespace = namespace.as_str();
    let binding = marker
        .as_ref()
        .map(|marker| redis::RedisClusterInstance::new(instance_id, &marker.generation))
        .transpose()?;
    let socket_directory = binding
        .as_ref()
        .map(|instance| {
            redis::RedisSocketDirectory::new(redis_connection.clone(), redis_namespace, instance)
                .map(|directory| {
                    Arc::new(directory) as Arc<dyn gateway_core::upstream::SocketDirectory>
                })
        })
        .transpose()?;
    let cooldowns = Arc::new(redis::RedisCredentialCooldownRepository::new(
        redis_connection.clone(),
        redis_namespace,
    )?);
    let provider_accounts = Arc::new(
        postgres::PgProviderAccountRepository::new(pool.clone())
            .with_account_error_protection(cooldowns.clone()),
    );
    let account_store: Arc<dyn ProviderAccountStore> = provider_accounts;

    let credential_leases =
        redis::RedisCredentialLeaseRepository::new(redis_connection.clone(), redis_namespace)?
            .with_cluster_instance(binding.as_ref(), &redis_client);
    let admin_account_runtime = Arc::new(redis::RedisAdminAccountRuntimeStore::new(
        cooldowns.as_ref().clone(),
        credential_leases.clone(),
    ));
    let provider_leases = Arc::new(redis::RedisProviderLeaseCoordinator::new(
        credential_leases.clone(),
    ));
    let provider_session_affinity: Arc<
        dyn gateway_core::provider_ports::ProviderSessionAffinityPort,
    > = Arc::new(redis::RedisProviderSessionAffinityRepository::new(
        redis_connection.clone(),
        redis_namespace,
    )?);
    let credential_state = Arc::new(redis::RedisCredentialStateRepository::new(
        redis_connection.clone(),
        redis_namespace,
    )?);
    let artifact_profiles = Arc::new(redis::RedisProviderArtifactProfileRepository::new(
        redis_connection.clone(),
        redis_namespace,
    )?);
    let runtime_policy = Arc::new(postgres::PgRuntimeSettingsRepository::new(pool.clone()));
    let oauth_pending = Arc::new(redis::RedisOAuthPendingFlowRepository::new(
        redis_connection.clone(),
        redis_namespace,
    )?);

    let advisory_sessions = Arc::new(postgres::AdvisorySessions::new(&pool));
    let plugins = Arc::new(postgres::PgPluginStore::with_advisory_sessions(
        pool.clone(),
        advisory_sessions.clone(),
    ));
    if !read_only {
        plugins.recover_abandoned_state_transitions().await?;
    }
    let usage_data = Arc::new(postgres::PgUsageDataStore::new(
        pool.clone(),
        observability_query_budget.clone(),
    ));
    let admissions = Arc::new(
        redis::RedisClientAdmissionRepository::new(redis_connection.clone(), redis_namespace)?
            .with_cluster_instance(binding.as_ref(), &redis_client),
    );
    let queues = Arc::new(redis::RedisQueueStore::new(
        credential_leases.clone(),
        admissions.clone(),
    ));
    let admin_ports = AdminStorePorts::new(
        AdminAccountStorePorts::new(
            Arc::new(postgres::PgAdminAccountStore::with_advisory_sessions(
                pool.clone(),
                Some(Arc::clone(&cooldowns) as Arc<dyn ProviderCooldownPort>),
                observability_query_budget.clone(),
                advisory_sessions,
            )),
            admin_account_runtime.clone(),
            Arc::new(
                postgres::PgAccountGroupRepository::new(
                    pool.clone(),
                    observability_query_budget.clone(),
                )
                .with_timezone(config.timezone),
            ),
            Arc::new(postgres::account_schedules::PgScheduleStore(pool.clone())),
            Arc::new(postgres::PgProxyRepository::new(pool.clone())),
        ),
        Arc::new(AuthStoreAdapter {
            keys: postgres::PgAdminClientKeyStore::new(pool.clone()),
            security: postgres::PgAdminSecurityAuditRepository::new(pool.clone()),
            control_plane: postgres::PgControlPlaneRepository::new(pool.clone()),
            state: redis::RedisAuthStateRepository::new(redis_connection.clone(), redis_namespace)?,
        }),
        Arc::new(postgres::PgAdminClientKeyStore::new(pool.clone())),
        queues,
        Arc::new(
            postgres::PgAdminObservabilityStore::new(
                pool.clone(),
                Some(admin_account_runtime),
                observability_query_budget.clone(),
            )
            .with_timezone(config.timezone),
        ),
        Arc::new(AdminSettingsStoreAdapter {
            control_plane: postgres::PgControlPlaneRepository::new(pool.clone()),
        }),
        backup_ports(pool.clone(), &config, observability_query_budget.clone())?,
        Arc::new(postgres::PgMigrationStore(pool.clone())),
        plugins.clone(),
        plugins.clone(),
        plugins,
        usage_data,
        instance_id.to_owned(),
        Arc::new(postgres::import_tasks::PgImportTaskStore(pool.clone())),
    );

    let execution_repository = Arc::new(postgres::PgExecutionStore::new(
        pool.clone(),
        observability_query_budget.clone(),
    ));
    let (execution, execution_writer) = postgres::BufferedExecutionStore::with_pool_limit(
        Arc::clone(&execution_repository),
        config.pool.max_connections,
    );
    let execution = Arc::new(execution);
    let diagnostics: Arc<dyn gateway_core::diagnostics::OperationalDiagnostics> = execution.clone();
    let (client_key_usage, client_key_usage_writer) =
        postgres::PgClientApiKeyUsageSink::new(pool.clone());
    let retention = Arc::new(postgres::PgRetentionRepository::new(
        pool.clone(),
        observability_query_budget.clone(),
    ));
    // Continuation affinity 是下一轮请求的路由事实，Core 必须直接等待 Redis 确认
    let continuation: Arc<dyn gateway_core::engine::continuation::NativeContinuationPort> =
        Arc::new(redis::RedisNativeContinuationRepository::new(
            redis_connection.clone(),
            redis_namespace,
        )?);
    let (admissions, admission_release_writer) =
        redis::BufferedClientAdmissionPort::new(admissions, diagnostics.clone());
    let (budgets, budget_writer) = postgres::BufferedClientBudgetStore::new(
        postgres::PgClientBudgetStore::new(pool.clone())
            .with_timezone(config.timezone)
            .with_cluster_instance(cluster_instance),
        diagnostics.clone(),
    );
    let core_ports = CoreStorePorts::new(
        execution,
        (
            Arc::new(admissions),
            Arc::new(postgres::PgClientAdmissionRecoveryRepository::new(
                pool.clone(),
            )),
        ),
        continuation,
        (
            Arc::new(
                postgres::PgRuntimeSnapshotRepository::new(pool.clone())
                    .with_timezone(config.timezone),
            ),
            Arc::new(redis::RedisRuntimeChangeRepository::new(
                redis_client,
                redis_connection.clone(),
                redis_namespace,
            )?),
        ),
        Arc::new(client_key_usage),
        diagnostics.clone(),
    )
    .with_account_error_protection(cooldowns.clone())
    .with_revision_confirmation(marker.is_some())
    .with_budget(Arc::new(budgets))
    .with_session_affinity(Arc::clone(&provider_session_affinity))
    .with_session_protection(Arc::new(redis::RedisSessionProtectionRepository::new(
        redis_connection.clone(),
        redis_namespace,
    )?))
    .with_client_retry_store(Arc::new(redis::RedisClientRetryRepository::new(
        redis_connection.clone(),
        redis_namespace,
    )?));

    let lease_cleanup = provider_leases.cleanup_worker();
    let provider_ports = ProviderStorePorts::new(
        account_store,
        provider_leases,
        provider_session_affinity,
        Arc::new(redis::RedisProviderSessionExclusionRepository::new(
            redis_connection.clone(),
            redis_namespace,
        )?),
        credential_state.clone(),
        artifact_profiles,
        credential_state,
        cooldowns,
        runtime_policy,
        oauth_pending,
        diagnostics.clone(),
    );
    let recent_requests = if matches!(mode, StoreMode::Runtime) && !read_only {
        let persistence = gateway_core::engine::RecentRequestPersistence::new(
            provider_ports.account_feedback(),
            Arc::new(
                redis::RedisRecentRequestRepository::new(
                    redis_connection.clone(),
                    redis_namespace,
                )?
                .with_cluster_instance(cluster_instance),
            ),
        );
        if let Err(error) = persistence.restore().await {
            tracing::warn!(%error, "近期请求统计恢复失败，将重新积累");
        }
        Some(persistence)
    } else {
        None
    };
    let worker_leader_lease = Arc::new(redis::worker_lease::RedisWorkerLeaderLeasePort::new(
        credential_leases,
    ));
    let health_probes: Vec<Arc<dyn HealthProbe>> = vec![
        Arc::new(PostgresHealthProbe::new(
            pool.clone(),
            config.pool.max_connections,
        )),
        Arc::new(RedisHealthProbe {
            connection: redis_connection,
            marker,
        }),
    ];
    let (worker_contributions, command_writers) = match mode {
        StoreMode::Runtime => (
            store_worker_contributions(
                execution_repository,
                execution_writer,
                client_key_usage_writer,
                admission_release_writer,
                budget_writer,
                lease_cleanup,
                recent_requests,
            )?,
            None,
        ),
        StoreMode::CommandLine => (
            Vec::new(),
            Some(CommandStoreWriters {
                execution: execution_writer,
                client_key_usage: client_key_usage_writer,
                admission_release: admission_release_writer,
                budget: budget_writer,
            }),
        ),
    };
    let analytics =
        postgres::PgRequestAnalyticsRepository::new(pool.clone(), observability_query_budget)
            .with_projection_work_mem_mb(config.pool.analytics_projection_work_mem_mb);
    Ok(StoreBundle {
        socket_directory,
        pool,
        analytics,
        diagnostics,
        admin_ports,
        core_ports,
        provider_ports,
        retention,
        worker_leader_lease,
        health_probes,
        worker_contributions,
        command_writers,
        command_drain: None,
    })
}

/// 构造备份控制面的仓储、导出器与对象存储适配器
pub(crate) fn backup_ports(
    pool: sqlx::PgPool,
    config: &StoreConfig,
    budget: postgres::ObservabilityQueryBudget,
) -> StoreResult<BackupStorePorts> {
    let staging = Arc::new(backup::staging::StagingArea::open(
        config.backup_staging_dir().to_path_buf(),
        backup::staging::DEFAULT_MAX_ARCHIVE_BYTES,
    )?);
    let repository = Arc::new(postgres::PgBackupRepository::new(pool.clone()));
    let dump = Arc::new(backup::pg_dump::PgDumpAdapter::new(
        staging,
        config.database.url.clone(),
        config.database.password.clone(),
        pool,
        budget,
    ));
    let object_store = Arc::new(backup::s3::S3ObjectStoreAdapter::new());
    Ok(BackupStorePorts::new(repository, dump, object_store))
}
