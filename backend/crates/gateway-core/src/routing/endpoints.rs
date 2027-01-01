//! 同一发布代次内按 HTTP 方法、传输、路径模板和模型归属分派端点

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::{
    FrozenAccountScope, ProviderKind, ProviderRegistryView, PublicModelId, RuntimeSnapshot,
};
use crate::operation::{EndpointAccount, EndpointMatch, ProviderEndpoint};
use crate::validation::RoutingError;

#[derive(Debug, Clone)]
enum Segment {
    Literal(String),
    Parameter(String),
}

impl Segment {
    fn matches(&self, value: &str) -> bool {
        match self {
            Self::Literal(text) => text == value,
            Self::Parameter(_) => !value.is_empty(),
        }
    }
}

#[derive(Debug, Clone)]
struct Route {
    provider: ProviderKind,
    endpoint: ProviderEndpoint,
    segments: Vec<Segment>,
}

fn valid_path(path: &str) -> bool {
    path.starts_with('/') && !path.contains(['?', '#']) && !path.chars().any(char::is_control)
}

impl Route {
    fn new(provider: ProviderKind, endpoint: ProviderEndpoint) -> Result<Self, RoutingError> {
        if !super::valid_provider_id(provider.as_str())
            || !valid_path(&endpoint.path)
            || http::Method::from_bytes(endpoint.method.as_bytes()).is_err()
            || (endpoint.websocket && endpoint.method != http::Method::GET.as_str())
            || endpoint.operation.trim().is_empty()
            || endpoint.operation.len() > 128
            || endpoint.operation.chars().any(char::is_control)
            || endpoint.model.as_ref().is_some_and(String::is_empty)
        {
            return Err(RoutingError::InvalidIdentifier);
        }
        let mut names = BTreeSet::new();
        let mut segments = Vec::new();
        for part in endpoint.path[1..].split('/') {
            if let Some(name) = part
                .strip_prefix('{')
                .and_then(|rest| rest.strip_suffix('}'))
            {
                if name.is_empty() || name.contains(['{', '}']) || !names.insert(name) {
                    return Err(RoutingError::InvalidIdentifier);
                }
                segments.push(Segment::Parameter(name.to_owned()));
            } else if part.contains(['{', '}']) {
                return Err(RoutingError::InvalidIdentifier);
            } else {
                segments.push(Segment::Literal(part.to_owned()));
            }
        }
        if let EndpointAccount::Bound { parameter } = &endpoint.account
            && !names.contains(parameter.as_str())
        {
            return Err(RoutingError::InvalidIdentifier);
        }
        Ok(Self {
            provider,
            endpoint,
            segments,
        })
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.segments.len() == other.segments.len()
            && self
                .segments
                .iter()
                .zip(&other.segments)
                .all(|(left, right)| match (left, right) {
                    (Segment::Literal(value), part) | (part, Segment::Literal(value)) => {
                        part.matches(value)
                    }
                    _ => true,
                })
    }

    fn matches(&self, path: &str) -> bool {
        let mut parts = path[1..].split('/');
        self.segments
            .iter()
            .all(|part| parts.next().is_some_and(|value| part.matches(value)))
            && parts.next().is_none()
    }

    fn parameters(&self, path: &str) -> BTreeMap<String, String> {
        self.segments
            .iter()
            .zip(path[1..].split('/'))
            .filter_map(|(part, value)| match part {
                Segment::Parameter(name) => Some((name.clone(), value.to_owned())),
                Segment::Literal(_) => None,
            })
            .collect()
    }

    fn requires_model(&self) -> bool {
        self.endpoint.model.as_deref() == Some("$model")
    }
}

/// HTTP 和 WebSocket 各自匹配，查找不执行插件或读取请求正文
#[derive(Debug, Clone, Default)]
pub struct EndpointRegistry {
    http: BTreeMap<String, Vec<Route>>,
    websocket: BTreeMap<String, Vec<Route>>,
}

impl EndpointRegistry {
    // 只有存在未注册或归属冲突的平台时才复制路由表，共享路径在过滤后再判定歧义
    pub(super) fn filtered(&self, registered: impl Fn(&ProviderKind) -> bool) -> Option<Self> {
        if self
            .http
            .values()
            .chain(self.websocket.values())
            .flatten()
            .all(|route| registered(&route.provider))
        {
            return None;
        }
        let mut table = self.clone();
        for routes in table.http.values_mut().chain(table.websocket.values_mut()) {
            routes.retain(|route| registered(&route.provider));
        }
        Some(table)
    }

    pub(super) fn for_provider<'a>(
        &'a self,
        provider: &'a ProviderKind,
    ) -> impl Iterator<Item = &'a ProviderEndpoint> {
        self.http
            .values()
            .chain(self.websocket.values())
            .flatten()
            .filter(move |route| &route.provider == provider)
            .map(|route| &route.endpoint)
    }

    pub fn new(
        entries: impl IntoIterator<Item = (ProviderKind, ProviderEndpoint)>,
    ) -> Result<Self, RoutingError> {
        let mut registry = Self::default();
        for (provider, endpoint) in entries {
            let route = Route::new(provider, endpoint)?;
            let table = if route.endpoint.websocket {
                &mut registry.websocket
            } else {
                &mut registry.http
            };
            let routes = table.entry(route.endpoint.method.clone()).or_default();
            if routes
                .iter()
                .any(|other| other.provider == route.provider && other.overlaps(&route))
            {
                return Err(RoutingError::DuplicateEntity {
                    entity: "provider endpoint",
                    id: route.endpoint.path,
                });
            }
            routes.push(route);
        }
        Ok(registry)
    }

    fn lookup(
        &self,
        method: &str,
        path: &str,
        websocket: bool,
        provider: Option<&ProviderKind>,
    ) -> Option<&Route> {
        if !valid_path(path) {
            return None;
        }
        let table = if websocket {
            &self.websocket
        } else {
            &self.http
        };
        let mut routes = table
            .get(method)?
            .iter()
            .filter(|route| route.matches(path));
        let mut selected = routes.next()?;
        // 不同实例仅能按已解析模型共享端点，有歧义时只隔离相交的具体路径
        for other in routes {
            if !selected.requires_model() || !other.requires_model() {
                return None;
            }
            if provider == Some(&other.provider) {
                selected = other;
            }
        }
        Some(selected)
    }

    #[must_use]
    pub fn contains(&self, method: &str, path: &str, websocket: bool) -> bool {
        self.lookup(method, path, websocket, None).is_some()
    }

    #[must_use]
    pub fn requires_model(&self, method: &str, path: &str, websocket: bool) -> bool {
        self.lookup(method, path, websocket, None)
            .is_some_and(Route::requires_model)
    }
}

/// 预检和认证后解析均先排除本代没有唯一归属的端点，再检查共享路径的歧义
#[derive(Clone, Copy)]
pub struct RegisteredEndpoints<'a> {
    table: &'a EndpointRegistry,
}

impl RegisteredEndpoints<'_> {
    #[must_use]
    pub fn contains(self, method: &str, path: &str, websocket: bool) -> bool {
        self.table.contains(method, path, websocket)
    }

    #[must_use]
    pub fn requires_model(self, method: &str, path: &str, websocket: bool) -> bool {
        self.table.requires_model(method, path, websocket)
    }
}

impl RuntimeSnapshot {
    /// 仅当前代次完整匹配的注册端点才能进入计划，账号范围取模型操作、账号、分组与请求的交集
    pub(super) fn endpoint_scope(
        &self,
        matched: &EndpointMatch,
        scope: &Arc<FrozenAccountScope>,
    ) -> Result<Arc<FrozenAccountScope>, RoutingError> {
        let endpoint = &matched.endpoint;
        let unavailable = || RoutingError::NoCapableProviderEndpoint {
            provider: matched.provider.as_str().to_owned(),
        };
        let expected = self
            .resolve_endpoint(
                &endpoint.method,
                &matched.path,
                endpoint.websocket,
                matched.requested_model.as_ref().map(PublicModelId::as_str),
            )
            .map_err(|_| unavailable())?;
        if &expected != matched {
            return Err(unavailable());
        }
        let accounts: BTreeSet<_> = if let Some(id) = &matched.requested_model {
            let target = self.qualified_model(id.as_str()).ok_or_else(unavailable)?;
            if scope.groups_deny_model(Some(target.target.as_str())) {
                return Err(RoutingError::GroupModelDenied);
            }
            target
                .sources()
                .filter(|source| {
                    source
                        .capabilities
                        .supports_endpoint_operation(&endpoint.operation)
                })
                .flat_map(|source| {
                    Self::authorized_source_accounts(
                        &matched.provider,
                        target.target.as_str(),
                        &source.accounts,
                        scope,
                    )
                })
                .cloned()
                .collect()
        } else if endpoint.account == EndpointAccount::None {
            return Ok(Arc::clone(scope));
        } else {
            scope
                .allowed_account_ids()
                .filter(|id| {
                    scope.account_provider(id) == Some(&matched.provider)
                        && scope.allows_unidentified_model(id)
                })
                .cloned()
                .collect()
        };
        // 空集合在 restricted_to 中表示不额外收窄，不能把空交集传回原始账号池
        if accounts.is_empty() {
            return Err(unavailable());
        }
        Ok(Arc::new(scope.restricted_to(&BTreeSet::new(), &accounts)))
    }

    #[must_use]
    pub fn endpoints(&self) -> Option<RegisteredEndpoints<'_>> {
        self.registry().endpoints()
    }

    pub fn resolve_endpoint(
        &self,
        method: &str,
        path: &str,
        websocket: bool,
        model: Option<&str>,
    ) -> Result<EndpointMatch, RoutingError> {
        self.registry()
            .resolve_endpoint(method, path, websocket, model)
    }
}

impl<'a> ProviderRegistryView<'a> {
    #[must_use]
    pub fn endpoints(self) -> Option<RegisteredEndpoints<'a>> {
        Some(RegisteredEndpoints {
            table: self.snapshot.extensions()?.registered_endpoints()?,
        })
    }

    pub fn resolve_endpoint(
        self,
        method: &str,
        path: &str,
        websocket: bool,
        model: Option<&str>,
    ) -> Result<EndpointMatch, RoutingError> {
        let missing = || RoutingError::NotFound {
            entity: "provider endpoint",
            id: method.to_owned(),
        };
        let generation = self.snapshot.extensions().ok_or_else(missing)?;
        let selected = model.and_then(|name| self.snapshot.qualified_model(name));
        let route = self
            .endpoints()
            .and_then(|registry| {
                registry.table.lookup(
                    method,
                    path,
                    websocket,
                    selected.as_ref().map(|model| model.provider),
                )
            })
            .ok_or_else(missing)?;
        let requested_model = match route.endpoint.model.as_deref() {
            None => None,
            Some("$model") => Some(PublicModelId::new(
                model.ok_or(RoutingError::InvalidIdentifier)?,
            )),
            Some(name) => Some(PublicModelId::new(format!("{}/{name}", route.provider))),
        }
        .transpose()
        .map_err(|_| RoutingError::InvalidIdentifier)?;
        let upstream_model = if let Some(id) = &requested_model {
            let target = if route.requires_model() {
                selected
            } else {
                self.snapshot.qualified_model(id.as_str())
            }
            .ok_or_else(missing)?;
            if target.provider != &route.provider
                || !target.sources().any(|source| {
                    source
                        .capabilities
                        .supports_endpoint_operation(&route.endpoint.operation)
                })
            {
                return Err(missing());
            }
            Some(target.target.clone())
        } else {
            None
        };
        Ok(EndpointMatch {
            provider: route.provider.clone(),
            endpoint: route.endpoint.clone(),
            path: path.to_owned(),
            parameters: route.parameters(path),
            requested_model,
            upstream_model,
            generation: generation.id().clone(),
        })
    }
}
