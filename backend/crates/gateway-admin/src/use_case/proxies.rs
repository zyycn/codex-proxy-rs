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

use super::{map_store_error, publish_committed};
use crate::{
    model::{
        AdminError, AdminErrorKind, MutationContext, Revision,
        provider_credentials::ProviderQuotaRequest, proxies::*,
    },
    ports::{
        provider::ProviderAdminRegistry,
        proxy::{
            PROXY_ARTIFACT, PROXY_BUSY, PROXY_REFERENCE, PROXY_UPDATE_SOURCE, PluginProxyAccess,
            ProbeRoute, ProxyProbe, ProxyStore,
        },
        store::{AdminStoreErrorKind, PLUGIN_ACCOUNT_REFERENCE},
    },
};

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
            return Err(AdminError::invalid("代理已禁用，请启用后再选择"));
        }
        Ok(record.proxy)
    }
}

async fn list_proxies(
    store: &dyn ProxyStore,
    query: ProxyListQuery,
) -> Result<ProxyPage, AdminError> {
    if query.page == 0 || query.search.len() > 256 || query.search.chars().any(char::is_control) {
        return Err(AdminError::invalid("代理查询参数不合法"));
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
    async fn create_batch(
        &self,
        commands: Vec<Result<NewProxy, AdminError>>,
        context: &MutationContext,
    ) -> Result<Vec<ProxyBatchResult<ProxyMutation>>, AdminError>;
    async fn test_batch(
        &self,
        commands: Vec<Result<TestProxy, AdminError>>,
        context: &MutationContext,
    ) -> Result<Vec<ProxyBatchResult<ProxyRecord>>, AdminError>;
    async fn list(&self, query: ProxyListQuery) -> Result<ProxyPage, AdminError>;
    async fn list_accounts(
        &self,
        query: ProxyAccountListQuery,
    ) -> Result<ProxyAccountPage, AdminError>;
    async fn remove_accounts(
        &self,
        proxy_id: &str,
        account_ids: Vec<String>,
        context: &MutationContext,
    ) -> Result<Revision, AdminError>;
    async fn create(
        &self,
        command: NewProxy,
        context: &MutationContext,
    ) -> Result<ProxyMutation, AdminError>;
    async fn update(
        &self,
        command: UpdateProxy,
        context: &MutationContext,
    ) -> Result<ProxyMutation, AdminError>;
    async fn delete_batch(
        &self,
        commands: Vec<Result<DeleteProxy, AdminError>>,
        context: &MutationContext,
    ) -> Result<Vec<ProxyBatchResult<Revision>>, AdminError>;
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
    fn test_slot(&self) -> Result<tokio::sync::SemaphorePermit<'_>, AdminError> {
        self.test_slots
            .try_acquire()
            .map_err(|_| AdminError::new(AdminErrorKind::RateLimited, "代理测试已达并发上限"))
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
        if settings.targets.len() > 32 {
            return Err(AdminError::invalid("最多可配置 32 个测试目标"));
        }
        let mut names = std::collections::HashSet::new();
        for target in &mut settings.targets {
            target.name = target.name.trim().to_owned();
            if target.name.is_empty()
                || target.name.chars().count() > 100
                || target.name.chars().any(char::is_control)
            {
                return Err(AdminError::invalid("目标名称需要 1 至 100 个字符"));
            }
            if !names.insert(target.name.as_str()) {
                return Err(AdminError::invalid("测试目标名称重复"));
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
                .ok_or_else(|| AdminError::invalid("请输入不含凭据和片段的 HTTPS 目标地址"))?;
            if raw.len() > 2048 || url.as_str().len() > 2048 {
                return Err(AdminError::invalid("目标地址不能超过 2048 字节"));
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
            return Err(AdminError::conflict("测试目标已更新，请重新选择"));
        }
        let target = settings
            .targets
            .iter()
            .find(|target| target.name == name)
            .ok_or_else(|| AdminError::not_found("测试目标不存在"))?;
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
        context: &MutationContext,
    ) -> Result<Vec<ProxyBatchResult<ProxyMutation>>, AdminError> {
        validate_batch_size(commands.len())?;
        Ok(run_mutations(commands, |command| self.create(command, context)).await)
    }

    async fn test_batch(
        &self,
        commands: Vec<Result<TestProxy, AdminError>>,
        context: &MutationContext,
    ) -> Result<Vec<ProxyBatchResult<ProxyRecord>>, AdminError> {
        validate_batch_targets(&commands, |command| &command.id)?;
        let stopped = AtomicBool::new(false);
        // 与单条测试共用全局容量，批次最多占用两槽，保留交互操作的容量
        Ok(stream::iter(commands)
            .map(|command| {
                let stopped = &stopped;
                async move {
                    if stopped.load(Ordering::Relaxed) {
                        return ProxyBatchResult::Skipped;
                    }
                    let result = match command {
                        Ok(command) => {
                            self.test(
                                &command.id,
                                command.revision,
                                command.detect_location,
                                context,
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    };
                    if result.as_ref().is_err_and(batch_should_stop) {
                        stopped.store(true, Ordering::Relaxed);
                    }
                    ProxyBatchResult::Completed(result)
                }
            })
            .buffered(2)
            .collect()
            .await)
    }

    async fn remove_accounts(
        &self,
        proxy_id: &str,
        account_ids: Vec<String>,
        context: &MutationContext,
    ) -> Result<Revision, AdminError> {
        validate_proxy_id(proxy_id)?;
        if !(1..=MAX_PROXY_ACCOUNT_REMOVALS).contains(&account_ids.len()) {
            return Err(AdminError::invalid("一次需要提交 1 至 1000 个账号"));
        }
        let mut unique = std::collections::HashSet::with_capacity(account_ids.len());
        let ids = account_ids
            .into_iter()
            .map(|id| ProviderAccountId::new(id).map_err(|_| AdminError::invalid("账号 ID 不合法")))
            .collect::<Result<Vec<_>, _>>()?;
        if ids.iter().any(|id| !unique.insert(id)) {
            return Err(AdminError::invalid("批量解绑不能包含重复账号"));
        }
        let revision = self
            .store
            .remove_accounts(proxy_id, &ids, context)
            .await
            .map_err(|error| {
                if error.kind() == AdminStoreErrorKind::Conflict {
                    AdminError::conflict("账号的代理绑定已变化，请刷新后重试")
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
            return Err(AdminError::invalid("关联账号查询参数不合法"));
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

    async fn create(
        &self,
        mut command: NewProxy,
        context: &MutationContext,
    ) -> Result<ProxyMutation, AdminError> {
        command.name = validate_name(&command.name)?;
        command.location = command
            .location
            .map(|location| location.normalized())
            .transpose()
            .map_err(|_| AdminError::invalid("代理位置不合法"))?;
        command.test = if command.auto_location {
            Some(self.probe(ProbeRoute::Proxy(&command.proxy), true).await?)
        } else {
            None
        };
        let result = self
            .store
            .create(command, context)
            .await
            .map_err(|error| map_store_error(error, "proxy"))?;
        publish_committed(self.snapshot.as_ref(), result.config_revision).await?;
        Ok(result)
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
            .map_err(|_| AdminError::invalid("代理位置不合法"))?;
        // 只在开启自动模式或连接地址变化时检测，普通编辑不刷新已识别位置
        command.test = None;
        if command.auto_location.is_some() || command.proxy.is_some() {
            let current = self
                .store
                .get(&command.id)
                .await
                .map_err(|error| map_store_error(error, "proxy"))?;
            if current.revision != command.revision {
                return Err(AdminError::conflict("代理已被修改，请刷新后重试"));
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
    ) -> Result<Vec<ProxyBatchResult<Revision>>, AdminError> {
        validate_batch_targets(&commands, |command| &command.id)?;
        let results = run_mutations(commands, |command| async move {
            validate_proxy_id(&command.id)?;
            self.store
                .delete(&command.id, command.revision, context)
                .await
                .map_err(|error| {
                    if error.kind() != AdminStoreErrorKind::Conflict {
                        return map_store_error(error, "proxy");
                    }
                    let message = match error.resource() {
                        PROXY_BUSY => "代理正被占用，请等待账号导入或代理操作结束后重试",
                        PLUGIN_ACCOUNT_REFERENCE => "请先在所属插件中解除账号与该代理的绑定",
                        PROXY_UPDATE_SOURCE => "请先在插件更新来源中更换或移除该代理",
                        PROXY_ARTIFACT => {
                            "已安装的插件版本仍引用该代理，删除相关版本后才会解除该引用"
                        }
                        PROXY_REFERENCE => "代理仍在使用，暂时无法删除",
                        _ => return map_store_error(error, "proxy"),
                    };
                    AdminError::conflict(message).with_source(error)
                })
        })
        .await;
        // 每项独立提交，即使后续失败也要发布已提交的最后一个版本
        if let Some(revision) = results.iter().rev().find_map(|result| match result {
            ProxyBatchResult::Completed(Ok(revision)) => Some(*revision),
            _ => None,
        }) {
            publish_committed(self.snapshot.as_ref(), revision).await?;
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
            return Err(AdminError::conflict("代理已被修改，请刷新后重新测试"));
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
        return Err(AdminError::invalid("代理 ID 不合法"));
    }
    Ok(())
}

fn validate_name(value: &str) -> Result<String, AdminError> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 100 || value.chars().any(char::is_control) {
        return Err(AdminError::invalid("代理名称需要 1 至 100 个字符"));
    }
    Ok(value.to_owned())
}

fn validate_batch_size(size: usize) -> Result<(), AdminError> {
    if size == 0 || size > MAX_PROXY_BATCH_SIZE {
        return Err(AdminError::invalid("一次需要提交 1 至 100 条代理"));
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
            return Err(AdminError::invalid("批量操作不能包含重复代理"));
        }
    }
    Ok(())
}

async fn run_mutations<C, T, F: Future<Output = Result<T, AdminError>>>(
    commands: Vec<Result<C, AdminError>>,
    apply: impl Fn(C) -> F,
) -> Vec<ProxyBatchResult<T>> {
    let mut results = Vec::with_capacity(commands.len());
    let mut stopped = false;
    for command in commands {
        if stopped {
            results.push(ProxyBatchResult::Skipped);
            continue;
        }
        let result = match command {
            Ok(command) => apply(command).await,
            Err(error) => Err(error),
        };
        stopped = result.as_ref().is_err_and(batch_should_stop);
        results.push(ProxyBatchResult::Completed(result));
    }
    results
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
