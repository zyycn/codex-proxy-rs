//! 执行扩展计划的冻结解析、入口请求事实与插件调用作用域

use super::provider::{Provider, ProviderRegistry};
use crate::{identity::ProviderKind, routing::extensions::ExtensionSetReference};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

/// 一次请求已经进入过的插件实例集合
///
/// Core 把它随子请求传播给策略与观察边界；Runtime 只据此跳过对应
/// 实例，不能自行扩大授权或改变路由
/// 集合同时用于拒绝 A → B → A 间接递归
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionCallScope {
    instance_ids: Arc<BTreeSet<String>>,
    request: Option<Arc<RequestContext>>,
    peer_route: Option<http::HeaderValue>,
}

impl ExtensionCallScope {
    /// 随本次执行与其子调用保留已校验的转发路径，不进入插件协议
    #[must_use]
    pub fn with_peer_route(mut self, path: http::HeaderValue) -> Self {
        self.peer_route = Some(path);
        self
    }

    #[must_use]
    pub fn peer_route(&self) -> Option<&http::HeaderValue> {
        self.peer_route.as_ref()
    }

    #[must_use]
    pub fn with_request(mut self, request: Arc<RequestContext>) -> Self {
        self.request = Some(request);
        self
    }

    #[must_use]
    pub fn request(&self) -> Option<&RequestContext> {
        self.request.as_deref()
    }

    #[must_use]
    pub fn shared_request(&self) -> Option<Arc<RequestContext>> {
        self.request.clone()
    }

    pub const MAXIMUM_DEPTH: usize = 4;

    #[must_use]
    pub fn contains(&self, instance_id: &str) -> bool {
        self.instance_ids.contains(instance_id)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.instance_ids.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.instance_ids.is_empty()
    }

    /// 返回加入当前发起实例后的新作用域；重复实例表示间接递归
    #[must_use]
    pub fn extending(&self, instance_id: String) -> Option<Self> {
        if self.contains(&instance_id) {
            return None;
        }
        let mut instance_ids = self.instance_ids.as_ref().clone();
        instance_ids.insert(instance_id);
        Some(Self {
            instance_ids: Arc::new(instance_ids),
            ..self.clone()
        })
    }
}

/// 宿主签发的父调用来源；身份裁决、执行链和实际资源仍由各自 owner 持有
#[derive(Clone, Debug)]
pub struct InvocationOrigin {
    pub request_id: String,
    pub call_id: String,
    pub cancellation: crate::lifecycle::CancellationToken,
    pub extensions: ExtensionCallScope,
    pub plan: Option<super::middleware::FrozenMiddlewarePlan>,
    pub effects: Option<Arc<super::nested::ExecutionEffects>>,
}

/// 同一代次的具体执行计划；不拥有发布状态，运行资源由对应发布集合保活
#[derive(Debug, Default)]
pub struct ExecutionExtensionPlans {
    /// 随本代静态目录发布的插件 Provider
    pub providers: ProviderRegistry,
    pub middleware: Option<Arc<dyn super::middleware::MiddlewarePlan>>,
    pub upstream_adapters: Option<Arc<dyn super::upstream_adapter::UpstreamAdapterPlan>>,
}

/// 路由后执行、响应处理和所有重试都读取同一份注册表
pub(super) struct FrozenProviders {
    builtins: ProviderRegistry,
    pub(super) extensions: Option<FrozenExecutionPlans>,
}

impl FrozenProviders {
    pub(super) const fn builtins(builtins: ProviderRegistry) -> Self {
        Self {
            builtins,
            extensions: None,
        }
    }

    pub(super) fn for_request(
        builtins: &ProviderRegistry,
        index: Option<&ExecutionExtensionIndex>,
        generation: Option<&ExtensionSetReference>,
    ) -> Self {
        Self {
            builtins: builtins.clone(),
            extensions: generation.and_then(|set| index?.resolve(set)),
        }
    }

    pub(super) fn get(&self, kind: &ProviderKind) -> Option<&Arc<dyn Provider>> {
        if kind.is_plugin() {
            self.extensions.as_ref()?.provider(kind)
        } else {
            self.builtins.get(kind)
        }
    }
}

/// 同一请求只查一次执行索引，发布代次与对应执行计划一起保活
pub(super) struct FrozenExecutionPlans {
    generation: ExtensionSetReference,
    plans: Arc<ExecutionExtensionPlans>,
}

impl FrozenExecutionPlans {
    fn provider(&self, kind: &ProviderKind) -> Option<&Arc<dyn Provider>> {
        self.generation
            .providers()
            .iter()
            .find(|entry| &entry.provider == kind)?;
        self.plans.providers.get(kind)
    }

    pub(super) fn middleware(&self) -> Option<super::middleware::FrozenMiddlewarePlan> {
        Some(super::middleware::FrozenMiddlewarePlan::new(
            self.plans.middleware.clone()?,
            self.generation.clone(),
        ))
    }

    pub(super) fn upstream_adapters(
        &self,
    ) -> Option<super::upstream_adapter::FrozenUpstreamAdapterPlan> {
        Some(super::upstream_adapter::FrozenUpstreamAdapterPlan::new(
            self.plans.upstream_adapters.clone()?,
            self.generation.clone(),
        ))
    }
}

/// 同一发布代次不能被静默替换
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("execution extension generation is already registered")]
pub struct ExtensionRegistrationError;

/// 仅以弱引用按冻结身份解析执行计划，不延长旧代次寿命或决定何时发布
#[derive(Clone, Default)]
pub struct ExecutionExtensionIndex {
    sets: Arc<
        std::sync::RwLock<
            std::collections::BTreeMap<
                crate::routing::extensions::ExtensionSetId,
                std::sync::Weak<ExecutionExtensionPlans>,
            >,
        >,
    >,
}

impl ExecutionExtensionIndex {
    pub fn register(
        &self,
        id: crate::routing::extensions::ExtensionSetId,
        plans: Arc<ExecutionExtensionPlans>,
    ) -> Result<Arc<ExecutionExtensionPlans>, ExtensionRegistrationError> {
        let mut sets = self
            .sets
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sets.retain(|_, plans| plans.strong_count() > 0);
        if sets.contains_key(&id) {
            return Err(ExtensionRegistrationError);
        }
        sets.insert(id, Arc::downgrade(&plans));
        Ok(plans)
    }

    fn resolve(&self, generation: &ExtensionSetReference) -> Option<FrozenExecutionPlans> {
        let plans = self
            .sets
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(generation.id())
            .and_then(std::sync::Weak::upgrade)?;
        Some(FrozenExecutionPlans {
            generation: generation.clone(),
            plans,
        })
    }

    /// 仅解析指定代次公布的插件平台，调用方持有该代次直至执行结束
    #[must_use]
    pub fn provider(
        &self,
        generation: &ExtensionSetReference,
        kind: &ProviderKind,
    ) -> Option<Arc<dyn Provider>> {
        if !kind.is_plugin() {
            return None;
        }
        self.resolve(generation)?.provider(kind).cloned()
    }

    #[must_use]
    pub fn middleware(
        &self,
        generation: &ExtensionSetReference,
    ) -> Option<super::middleware::FrozenMiddlewarePlan> {
        self.resolve(generation)?.middleware()
    }

    #[must_use]
    pub fn upstream_adapters(
        &self,
        generation: &ExtensionSetReference,
    ) -> Option<super::upstream_adapter::FrozenUpstreamAdapterPlan> {
        self.resolve(generation)?.upstream_adapters()
    }
}

/// 进入中间件链前的请求事实，正文由所属中间件资源持有
#[derive(PartialEq, Eq)]
pub struct RequestFacts {
    pub method: String,
    pub uri: String,
    pub http_version: String,
    pub headers: Vec<super::middleware::MiddlewareHeader>,
    pub peer_addr: Option<std::net::SocketAddr>,
    pub client_ip: Option<std::net::IpAddr>,
}

impl RequestFacts {
    #[must_use]
    pub fn freeze(self) -> Arc<RequestContext> {
        Arc::new(RequestContext {
            facts: self,
            projections: Mutex::default(),
        })
    }
}

/// 请求和派生调用共用的不可变入口，WebSocket 沿用握手时的快照
pub struct RequestContext {
    facts: RequestFacts,
    projections: Mutex<http::Extensions>,
}

impl RequestContext {
    #[must_use]
    pub fn facts(&self) -> &RequestFacts {
        &self.facts
    }

    /// 每种扩展投影只从入口事实构造一次，不能捕获当前阶段的改写或授权
    /// 投影表按需分配，随所属请求或连接一起释放
    #[must_use]
    pub fn projection<T: Send + Sync + 'static>(&self, project: fn(&RequestFacts) -> T) -> Arc<T> {
        let mut projections = self
            .projections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(projections.get_or_insert_with(|| Arc::new(project(&self.facts))))
    }
}

impl PartialEq for RequestContext {
    fn eq(&self, other: &Self) -> bool {
        self.facts == other.facts
    }
}

impl Eq for RequestContext {}

impl std::fmt::Debug for RequestContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // URI 查询与请求头可能包含凭据，不进入诊断日志
        formatter
            .debug_struct("RequestContext")
            .field("method", &self.facts.method)
            .field("http_version", &self.facts.http_version)
            .finish_non_exhaustive()
    }
}
