//! 账号出站代理的管理、账号解绑与连通性测试用例

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use futures::{StreamExt, stream};
use gateway_core::{
    account::{OutboundProxy, ProviderAccountId},
    routing::ProviderKind,
    runtime::SnapshotControl,
};
use tokio::sync::Semaphore;

use super::{map_store_error, publish_committed, publish_deletions};
use crate::{
    model::{
        AdminError, AdminErrorKind, BatchResult, MutationContext, Revision,
        problem::{AccountError, ProxyError},
        provider_credentials::ProviderQuotaRequest,
        proxies::*,
    },
    ports::{
        provider::ProviderAdminRegistry,
        proxy::{
            PROXY_ARTIFACT, PROXY_BUSY, PROXY_REFERENCE, PROXY_UPDATE_SOURCE, PluginProxyAccess,
            ProbeRoute, ProxyProbe, ProxyStore,
        },
        store::{AdminStoreError, AdminStoreErrorKind, PLUGIN_ACCOUNT_REFERENCE},
    },
};

const MAX_NAME_CHARS: usize = 100;

pub(crate) struct DefaultPluginProxyAccess {
    pub(crate) store: Arc<dyn ProxyStore>,
}

#[async_trait]
impl PluginProxyAccess for DefaultPluginProxyAccess {
    async fn list(&self, query: ProxyListQuery) -> Result<ProxyPage, AdminError> {
        list_proxies(self.store.as_ref(), query).await
    }

    async fn resolve(&self, id: &str) -> Result<OutboundProxy, AdminError> {
        validate_proxy_id(id)?;
        let record = self
            .store
            .get(id)
            .await
            .map_err(|error| map_store_error(error, "proxy"))?;
        // 显式选择代理时必须有可用配置，不能沿用账号停用代理后使用部署默认出口的语义
        if !record.enabled {
            return Err(AccountError::ProxyDisabled.into());
        }
        Ok(record.proxy)
    }
}

async fn list_proxies(
    store: &dyn ProxyStore,
    query: ProxyListQuery,
) -> Result<ProxyPage, AdminError> {
    if query.page == 0 || query.search.len() > 256 || query.search.chars().any(char::is_control) {
        return Err(ProxyError::QueryInvalid.into());
    }
    store
        .list(query)
        .await
        .map_err(|error| map_store_error(error, "proxy"))
}

#[async_trait]
pub trait ProxiesService: Send + Sync {
    async fn test_targets(&self) -> Result<ProxyTestTargets, AdminError>;
    async fn replace_test_targets(
        &self,
        settings: ProxyTestTargets,
        context: &MutationContext,
    ) -> Result<ProxyTestTargets, AdminError>;
    async fn test_target(
        &self,
        proxy_id: &str,
        name: &str,
        revision: Revision,
    ) -> Result<(String, TargetProbeResult), AdminError>;
    async fn test_target_batch(
        &self,
        ids: Vec<String>,
        name: &str,
        revision: Revision,
    ) -> Result<Vec<BatchResult<(String, TargetProbeResult)>>, AdminError>;
    async fn create_batch(
        &self,
        commands: Vec<Result<NewProxy, AdminError>>,
        test_after_create: bool,
        context: &MutationContext,
    ) -> Result<Vec<BatchResult<CreatedProxy>>, AdminError>;
    async fn test_batch(
        &self,
        commands: Vec<Result<TestProxy, AdminError>>,
        context: &MutationContext,
    ) -> Result<Vec<BatchResult<ProxyRecord>>, AdminError>;
    async fn list(&self, query: ProxyListQuery) -> Result<ProxyPage, AdminError>;
    async fn list_accounts(
        &self,
        query: ProxyAccountListQuery,
    ) -> Result<ProxyAccountPage, AdminError>;
    async fn remove_account(
        &self,
        proxy_id: &str,
        account_id: &str,
        context: &MutationContext,
    ) -> Result<Revision, AdminError>;
    async fn update(
        &self,
        command: UpdateProxy,
        context: &MutationContext,
    ) -> Result<ProxyMutation, AdminError>;
    async fn delete_batch(
        &self,
        commands: Vec<Result<DeleteProxy, AdminError>>,
        context: &MutationContext,
    ) -> Result<Vec<BatchResult<Revision>>, AdminError>;
    async fn test(
        &self,
        id: &str,
        revision: Revision,
        detect_location: bool,
        context: &MutationContext,
    ) -> Result<ProxyRecord, AdminError>;
    /// 探测未保存的连接地址、部署默认出口或服务器直连出口，不写入配置或修改账号绑定
    async fn probe(
        &self,
        proxy: ProbeRoute<'_>,
        detect_location: bool,
    ) -> Result<ProxyTestResult, AdminError>;
}

pub(crate) struct DefaultProxiesService {
    store: Arc<dyn ProxyStore>,
    probe: Arc<dyn ProxyProbe>,
    snapshot: Arc<dyn SnapshotControl>,
    providers: ProviderAdminRegistry,
    upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
    test_slots: Semaphore,
}

impl DefaultProxiesService {
    async fn prepare_create(&self, mut command: NewProxy) -> Result<NewProxy, AdminError> {
        command.name = validate_name(&command.name)?;
        command.location = command
            .location
            .map(|location| location.normalized())
            .transpose()
            .map_err(|_| ProxyError::LocationInvalid)?;
        command.test = if command.auto_location {
            Some(self.probe(ProbeRoute::Proxy(&command.proxy), true).await?)
        } else {
            None
        };
        Ok(command)
    }

    fn test_slot(&self) -> Result<tokio::sync::SemaphorePermit<'_>, AdminError> {
        self.test_slots
            .try_acquire()
            .map_err(|_| ProxyError::TestBusy.into())
    }

    pub(crate) fn new(
        store: Arc<dyn ProxyStore>,
        probe: Arc<dyn ProxyProbe>,
        snapshot: Arc<dyn SnapshotControl>,
        providers: ProviderAdminRegistry,
        upstream_info: Option<Arc<dyn crate::ports::peer::PeerUpstreamService>>,
    ) -> Self {
        Self {
            store,
            probe,
            snapshot,
            providers,
            upstream_info,
            test_slots: Semaphore::new(4),
        }
    }
}

#[async_trait]
impl ProxiesService for DefaultProxiesService {
    async fn test_targets(&self) -> Result<ProxyTestTargets, AdminError> {
        self.store
            .test_targets()
            .await
            .map_err(|error| map_store_error(error, "proxy test targets"))
    }

    async fn replace_test_targets(
        &self,
        mut settings: ProxyTestTargets,
        context: &MutationContext,
    ) -> Result<ProxyTestTargets, AdminError> {
        const MAX_TARGETS: usize = 32;
        const MAX_URL_BYTES: usize = 2048;
        if settings.targets.len() > MAX_TARGETS {
            return Err(ProxyError::TargetLimitExceeded { limit: MAX_TARGETS }.into());
        }
        let mut names = std::collections::HashSet::new();
        for target in &mut settings.targets {
            target.name = normalized_name(&target.name).ok_or(ProxyError::TargetNameInvalid {
                limit: MAX_NAME_CHARS,
            })?;
            if !names.insert(target.name.as_str()) {
                return Err(ProxyError::TargetNameDuplicate.into());
            }
            let raw = target.url.trim();
            let url = url::Url::parse(raw)
                .ok()
                .filter(|url| {
                    !raw.chars().any(char::is_control)
                        && url.scheme() == "https"
                        && url.has_host()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none()
                })
                .ok_or(ProxyError::TargetUrlInvalid)?;
            if raw.len() > MAX_URL_BYTES || url.as_str().len() > MAX_URL_BYTES {
                return Err(ProxyError::TargetUrlTooLong {
                    limit: MAX_URL_BYTES,
                }
                .into());
            }
            target.url = url.into();
        }
        settings.revision = self
            .store
            .replace_test_targets(&settings, context)
            .await
            .map_err(|error| map_store_error(error, "proxy test targets"))?;
        publish_committed(self.snapshot.as_ref(), settings.revision).await?;
        Ok(settings)
    }

    async fn test_target(
        &self,
        proxy_id: &str,
        name: &str,
        revision: Revision,
    ) -> Result<(String, TargetProbeResult), AdminError> {
        let _permit = self.test_slot()?;
        let settings = self.test_targets().await?;
        if settings.revision != revision {
            return Err(ProxyError::TargetChanged.into());
        }
        let target = settings
            .targets
            .iter()
            .find(|target| target.name == name)
            .ok_or(ProxyError::TargetNotFound)?;
        let record = self
            .store
            .get(proxy_id)
            .await
            .map_err(|error| map_store_error(error, "proxy"))?;
        let result = self.probe.test_target(&record.proxy, &target.url).await;
        Ok((record.name, result))
    }

    async fn create_batch(
        &self,
        commands: Vec<Result<NewProxy, AdminError>>,
        test_after_create: bool,
        context: &MutationContext,
    ) -> Result<Vec<BatchResult<CreatedProxy>>, AdminError> {
        validate_batch_size(commands.len())?;
        // 自动定位需要访问各自的出口，在持有数据库锁之前完成。
        let prepared = run_tests(
            commands,
            |command| self.prepare_create(command),
            batch_should_stop,
        )
        .await;
        let mut results = Vec::with_capacity(prepared.len());
        let mut valid = Vec::new();
        let mut indices = Vec::new();
        for item in prepared {
            results.push(match item {
                BatchResult::Completed(Ok(command)) => {
                    indices.push(results.len());
                    valid.push(command);
                    BatchResult::Skipped
                }
                BatchResult::Completed(Err(error)) => BatchResult::Completed(Err(error)),
                BatchResult::Skipped => BatchResult::Skipped,
            });
        }
        if valid.is_empty() {
            return Ok(results);
        }
        let stored = self
            .store
            .create(valid, context)
            .await
            .map_err(|error| map_store_error(error, "proxy"))?;
        if let Some(created) = stored.iter().find_map(|item| item.as_ref().ok()) {
            publish_committed(self.snapshot.as_ref(), created.config_revision).await?;
        }
        if stored.len() != indices.len() {
            return Err(AdminError::internal("代理创建结果数量不匹配"));
        }
        for (index, result) in indices.into_iter().zip(stored) {
            results[index] = BatchResult::Completed(
                result
                    .map(|mutation| CreatedProxy {
                        mutation,
                        test: None,
                    })
                    .map_err(|error| map_store_error(error, "proxy")),
            );
        }
        if !test_after_create {
            return Ok(results);
        }

        let mut pending = Vec::new();
        for result in &mut results {
            if let BatchResult::Completed(Ok(created)) = result {
                let record = &created.mutation.record;
                if record.last_test.is_some() {
                    // 自动定位已在保存时探测，不重复访问同一出口。
                    created.test = Some(BatchResult::Completed(Ok(record.clone())));
                } else {
                    pending.push(created);
                }
            }
        }
        let targets = pending
            .iter()
            .map(|created| {
                let record = &created.mutation.record;
                Ok((record.id.clone(), record.revision))
            })
            .collect();
        let tests = run_tests(
            targets,
            |(id, revision)| async move { self.test(&id, revision, true, context).await },
            batch_should_stop,
        )
        .await;
        for (created, test) in pending.into_iter().zip(tests) {
            created.test = Some(test);
        }
        Ok(results)
    }

    async fn test_batch(
        &self,
        commands: Vec<Result<TestProxy, AdminError>>,
        context: &MutationContext,
    ) -> Result<Vec<BatchResult<ProxyRecord>>, AdminError> {
        validate_batch_targets(&commands, |command| &command.id)?;
        Ok(run_tests(
            commands,
            |command| async move {
                self.test(
                    &command.id,
                    command.revision,
                    command.detect_location,
                    context,
                )
                .await
            },
            batch_should_stop,
        )
        .await)
    }

    async fn test_target_batch(
        &self,
        ids: Vec<String>,
        name: &str,
        revision: Revision,
    ) -> Result<Vec<BatchResult<(String, TargetProbeResult)>>, AdminError> {
        let commands = ids.into_iter().map(Ok).collect::<Vec<_>>();
        validate_batch_targets(&commands, |id| id)?;
        Ok(run_tests(
            commands,
            |id| async move { self.test_target(&id, name, revision).await },
            |error| {
                batch_should_stop(error)
                    || matches!(
                        error.kind(),
                        AdminErrorKind::Conflict | AdminErrorKind::RateLimited
                    )
            },
        )
        .await)
    }

    async fn remove_account(
        &self,
        proxy_id: &str,
        account_id: &str,
        context: &MutationContext,
    ) -> Result<Revision, AdminError> {
        validate_proxy_id(proxy_id)?;
        let account_id =
            ProviderAccountId::new(account_id.to_owned()).map_err(|_| AccountError::IdInvalid)?;
        let revision = self
            .store
            .remove_account(proxy_id, &account_id, context)
            .await
            .map_err(|error| {
                if error.kind() == AdminStoreErrorKind::Conflict {
                    AdminError::from(ProxyError::AccountBindingChanged).with_source(error)
                } else {
                    map_store_error(error, "proxy account")
                }
            })?;
        publish_committed(self.snapshot.as_ref(), revision).await?;
        Ok(revision)
    }

    async fn list_accounts(
        &self,
        query: ProxyAccountListQuery,
    ) -> Result<ProxyAccountPage, AdminError> {
        if query.proxy_id.is_empty()
            || query.proxy_id.len() > 128
            || query.proxy_id.chars().any(char::is_control)
            || query.page == 0
            || query.search.len() > 256
            || query.search.chars().any(char::is_control)
        {
            return Err(ProxyError::AccountQueryInvalid.into());
        }
        let mut page = self
            .store
            .list_accounts(query)
            .await
            .map_err(|error| map_store_error(error, "proxy"))?;
        page.items = stream::iter(page.items)
            .map(|mut account| async {
                account.plan_type_display = self
                    .providers
                    .plan_type_display(&account.provider_kind, account.plan_type.as_deref());
                if let Ok(kind) = ProviderKind::new(account.provider_kind.clone())
                    && let Ok(provider) = self.providers.require(&kind)
                    && let Ok(account_id) = ProviderAccountId::new(account.id.clone())
                {
                    if provider.supports_peer_connection(&account.authentication_kind)
                        && let Some(peer) = self.upstream_info.as_deref()
                    {
                        account.upstream = peer
                            .read_summary(&account_id)
                            .await
                            .ok()
                            .flatten()
                            .and_then(|quota| quota.upstream);
                    }
                    if account.plan_type_display.is_none() {
                        let cached_quota = provider
                            .quota(ProviderQuotaRequest {
                                account_id,
                                refresh: false,
                                rolling_usage: None,
                            })
                            .await
                            .ok();
                        account.plan_type_display = self.providers.resolve_account_plan(
                            &account.provider_kind,
                            &mut account.plan_type,
                            cached_quota.as_ref(),
                        );
                    }
                }
                account
            })
            .buffered(8)
            .collect()
            .await;
        Ok(page)
    }

    async fn list(&self, query: ProxyListQuery) -> Result<ProxyPage, AdminError> {
        list_proxies(self.store.as_ref(), query).await
    }

    async fn update(
        &self,
        mut command: UpdateProxy,
        context: &MutationContext,
    ) -> Result<ProxyMutation, AdminError> {
        command.name = validate_name(&command.name)?;
        command.location = command
            .location
            .map(|location| location.map(|value| value.normalized()).transpose())
            .transpose()
            .map_err(|_| ProxyError::LocationInvalid)?;
        // 只在开启自动模式或连接地址变化时检测，普通编辑不刷新已识别位置
        command.test = None;
        if command.auto_location.is_some() || command.proxy.is_some() {
            let current = self
                .store
                .get(&command.id)
                .await
                .map_err(|error| map_store_error(error, "proxy"))?;
            if current.revision != command.revision {
                return Err(ProxyError::Changed.into());
            }
            let proxy = command.proxy.as_ref().unwrap_or(&current.proxy);
            if command.auto_location.unwrap_or(current.auto_location)
                && (!current.auto_location || proxy != &current.proxy)
            {
                command.test = Some(self.probe(ProbeRoute::Proxy(proxy), true).await?);
            }
        }
        let result = self
            .store
            .update(command, context)
            .await
            .map_err(|error| map_store_error(error, "proxy"))?;
        publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
        Ok(result)
    }

    async fn delete_batch(
        &self,
        commands: Vec<Result<DeleteProxy, AdminError>>,
        context: &MutationContext,
    ) -> Result<Vec<BatchResult<Revision>>, AdminError> {
        validate_batch_targets(&commands, |command| &command.id)?;
        let mut valid = Vec::with_capacity(commands.len());
        let mut indices = Vec::with_capacity(commands.len());
        let mut results = Vec::with_capacity(commands.len());
        // 保留输入中的字段错误和位置，所有可执行项只交给仓储一次。
        for command in commands {
            match command.and_then(|command| {
                validate_proxy_id(&command.id)?;
                Ok(command)
            }) {
                Ok(command) => {
                    indices.push(results.len());
                    valid.push(command);
                    results.push(BatchResult::Skipped);
                }
                Err(error) => results.push(BatchResult::Completed(Err(error))),
            }
        }
        if valid.is_empty() {
            return Ok(results);
        }
        let stored = self
            .store
            .delete(valid, context)
            .await
            .map_err(|error| map_store_error(error, "proxy"))?;
        let deleted = publish_deletions(self.snapshot.as_ref(), stored, map_delete_error).await?;
        if deleted.len() != indices.len() {
            return Err(AdminError::internal("代理删除结果数量不匹配"));
        }
        for (index, result) in indices.into_iter().zip(deleted) {
            results[index] = result;
        }
        Ok(results)
    }

    async fn probe(
        &self,
        proxy: ProbeRoute<'_>,
        detect_location: bool,
    ) -> Result<ProxyTestResult, AdminError> {
        let _permit = self.test_slot()?;
        Ok(self.probe.test(proxy, detect_location).await)
    }

    async fn test(
        &self,
        id: &str,
        revision: Revision,
        detect_location: bool,
        context: &MutationContext,
    ) -> Result<ProxyRecord, AdminError> {
        let _permit = self.test_slot()?;
        let record = self
            .store
            .get(id)
            .await
            .map_err(|error| map_store_error(error, "proxy"))?;
        if record.revision != revision {
            return Err(ProxyError::ChangedBeforeTest.into());
        }
        // 手动解析只为本次测试请求位置，不改变自动跟随的持久配置
        let result = self
            .probe
            .test(
                ProbeRoute::Proxy(&record.proxy),
                record.auto_location || detect_location,
            )
            .await;
        let mutation = self
            .store
            .record_test(id, revision, result, context)
            .await
            .map_err(|error| map_store_error(error, "proxy"))?;
        if record.effective_location() != mutation.record.effective_location() {
            publish_committed(self.snapshot.as_ref(), mutation.config_revision).await?;
        }
        Ok(mutation.record)
    }
}

pub(super) fn validate_proxy_id(id: &str) -> Result<(), AdminError> {
    if id.is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
        return Err(ProxyError::IdInvalid.into());
    }
    Ok(())
}

fn normalized_name(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()
        && value.chars().count() <= MAX_NAME_CHARS
        && !value.chars().any(char::is_control))
    .then(|| value.to_owned())
}

fn validate_name(value: &str) -> Result<String, ProxyError> {
    normalized_name(value).ok_or(ProxyError::NameInvalid {
        limit: MAX_NAME_CHARS,
    })
}

fn validate_batch_size(size: usize) -> Result<(), AdminError> {
    if size == 0 || size > MAX_PROXY_BATCH_SIZE {
        return Err(ProxyError::BatchSizeInvalid {
            limit: MAX_PROXY_BATCH_SIZE,
        }
        .into());
    }
    Ok(())
}

fn validate_batch_targets<T>(
    commands: &[Result<T, AdminError>],
    id: impl Fn(&T) -> &str,
) -> Result<(), AdminError> {
    validate_batch_size(commands.len())?;
    let mut ids = std::collections::HashSet::with_capacity(commands.len());
    for command in commands.iter().flatten() {
        if !ids.insert(id(command)) {
            return Err(ProxyError::BatchDuplicate.into());
        }
    }
    Ok(())
}

async fn run_tests<C, T, F: Future<Output = Result<T, AdminError>>>(
    commands: Vec<Result<C, AdminError>>,
    test: impl Fn(C) -> F,
    stop: impl Fn(&AdminError) -> bool,
) -> Vec<BatchResult<T>> {
    let stopped = AtomicBool::new(false);
    // 与单条测试共用全局容量，批次最多占用两槽，保留交互操作的容量
    stream::iter(commands)
        .map(|command| {
            let stopped = &stopped;
            let test = &test;
            let stop = &stop;
            async move {
                if stopped.load(Ordering::Relaxed) {
                    return BatchResult::Skipped;
                }
                let result = match command {
                    Ok(command) => test(command).await,
                    Err(error) => Err(error),
                };
                if result.as_ref().is_err_and(stop) {
                    stopped.store(true, Ordering::Relaxed);
                }
                BatchResult::Completed(result)
            }
        })
        .buffered(2)
        .collect()
        .await
}

fn map_delete_error(error: AdminStoreError) -> AdminError {
    if error.kind() != AdminStoreErrorKind::Conflict {
        return map_store_error(error, "proxy");
    }
    let problem = match error.resource() {
        PROXY_BUSY => ProxyError::Busy,
        PLUGIN_ACCOUNT_REFERENCE => ProxyError::PluginAccountReference,
        PROXY_UPDATE_SOURCE => ProxyError::UpdateSourceReference,
        PROXY_ARTIFACT => ProxyError::ArtifactReference,
        PROXY_REFERENCE => ProxyError::InUse,
        _ => return map_store_error(error, "proxy"),
    };
    AdminError::from(problem).with_source(error)
}

fn batch_should_stop(error: &AdminError) -> bool {
    matches!(
        error.kind(),
        AdminErrorKind::Unauthorized
            | AdminErrorKind::Forbidden
            | AdminErrorKind::BadGateway
            | AdminErrorKind::UpstreamResultUnknown
            | AdminErrorKind::Unavailable
            | AdminErrorKind::Internal
    )
}
