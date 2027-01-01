//! 可组合的类型化作者入口，注册事实始终来自同一份规范化清单

pub mod methods;
mod typed;
mod validation;

use std::{collections::BTreeMap, future::Future, sync::Arc};

use crate::{
    Capability, ErrorCode, Manifest, PluginFault, Stage,
    call::{
        frontend_authentication::{
            FrontendAuthenticationIdentifier, FrontendAuthenticationRequest,
            FrontendAuthenticationResult,
        },
        management::{
            CommandInvocation, CommandRegistration, CommandResult, ManagementRegistration,
            ManagementRequest, ManagementResponse,
        },
        provider::{EndpointRequest, ProviderRegistration, ProviderRequest},
        registration::{REGISTER_METHOD, Registration},
        upstream_adapter::{UpstreamAdapterRegistration, UpstreamAdapterRequest},
    },
};

use super::{CallFuture, CallReply, MiddlewareInput, MiddlewareOutput, PluginCall, PluginHandler};

pub use typed::{Empty, Method, TypedCall, TypedReply};

type Handler = Arc<dyn Fn(PluginCall) -> CallFuture<'static> + Send + Sync>;

/// 作者配置错误只包含方法与能力标识，不输出清单中的敏感业务数据
#[derive(Debug, thiserror::Error)]
pub enum AuthorError {
    #[error("plugin author manifest is invalid: {0}")]
    Manifest(#[from] crate::ManifestError),
    #[error("plugin method is duplicated or not declared: {0}")]
    Method(&'static str),
    #[error("plugin method is required: {0}")]
    MissingMethod(&'static str),
}

/// 从作者清单组合处理器；不手写 `plugin.register` 或复制宿主握手的能力
pub struct PluginBuilder {
    manifest: Manifest,
    handlers: BTreeMap<&'static str, Handler>,
    declares_endpoints: bool,
}

impl PluginBuilder {
    /// 读取与 `cpr-plugin package --manifest` 相同的作者清单
    ///
    /// # Errors
    ///
    /// 作者清单无效、含构建元数据或未显式选择中间件阶段时失败
    pub fn from_json(source: &[u8]) -> Result<Self, AuthorError> {
        Ok(Self::from_validated(Manifest::from_author_slice(source)?))
    }

    /// 使用已经规范化的清单
    /// 通常优先使用 `from_json(include_bytes!(...))`
    ///
    /// # Errors
    ///
    /// 清单校验失败时返回错误
    pub fn from_manifest(manifest: Manifest) -> Result<Self, AuthorError> {
        manifest.validate()?;
        Ok(Self::from_validated(manifest))
    }

    fn from_validated(manifest: Manifest) -> Self {
        Self {
            manifest,
            handlers: BTreeMap::new(),
            declares_endpoints: false,
        }
    }

    /// 注册 SDK 定义的类型化方法，参数／载荷编码由方法合同决定
    ///
    /// # Errors
    ///
    /// 重复注册或对应能力未在作者清单声明时失败
    pub fn on<P, R, F, Fut>(mut self, method: Method<P, R>, handler: F) -> Result<Self, AuthorError>
    where
        P: Send + 'static,
        R: Send + 'static,
        F: Fn(TypedCall<P>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TypedReply<R>, PluginFault>> + Send + 'static,
    {
        if !validation::declared(&self.manifest, method) {
            return Err(AuthorError::Method(method.name()));
        }
        let handler = Arc::new(handler);
        self.insert(
            method.name(),
            Arc::new(move |call| {
                let handler = Arc::clone(&handler);
                Box::pin(async move {
                    let call = (method.decode)(call, method.stages)?;
                    (method.encode)(handler(call).await?)
                })
            }),
        )?;
        Ok(self)
    }

    /// 组合洋葱中间件，沿用 single-use next 与惰性正文，不建立另一套流式机制
    ///
    /// # Errors
    ///
    /// 未声明中间件或重复注册时失败
    pub fn middleware<C, F, Fut>(mut self, handler: F) -> Result<Self, AuthorError>
    where
        C: MiddlewareInput,
        F: Fn(C) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<C::Output, PluginFault>> + Send + 'static,
    {
        let declaration = self
            .manifest
            .contributes
            .get(&Capability::Middleware)
            .ok_or(AuthorError::Method(crate::call::middleware::HANDLE_METHOD))?;
        if declaration.stages.iter().any(|stage| !C::accepts(*stage)) {
            return Err(AuthorError::Method(crate::call::middleware::HANDLE_METHOD));
        }
        let stages = declaration.stages.clone();
        let handler = Arc::new(handler);
        self.insert(
            crate::call::middleware::HANDLE_METHOD,
            Arc::new(move |call| {
                let handler = Arc::clone(&handler);
                let allowed = stages.contains(&call.context.stage);
                Box::pin(async move {
                    if !allowed {
                        return Err(typed::invalid_input());
                    }
                    handler(C::decode(call)?).await?.encode()
                })
            }),
        )?;
        Ok(self)
    }

    /// 注册稳定认证器标识和认证处理器，执行身份仍由宿主映射
    ///
    /// # Errors
    /// 未声明入口认证或重复注册时失败
    pub fn frontend_authentication<F, Fut>(
        self,
        identifier: FrontendAuthenticationIdentifier,
        handler: F,
    ) -> Result<Self, AuthorError>
    where
        F: Fn(TypedCall<FrontendAuthenticationRequest>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TypedReply<FrontendAuthenticationResult>, PluginFault>>
            + Send
            + 'static,
    {
        self.register(methods::FRONTEND_IDENTIFIER, identifier)?
            .on(methods::FRONTEND_AUTHENTICATE, handler)
    }

    /// 仅绑定独立平台声明，可配合 [`Self::provider_endpoints`] 实现纯端点插件
    ///
    /// # Errors
    /// 未声明平台能力或重复注册时失败
    pub fn provider_registration(
        mut self,
        registration: ProviderRegistration,
    ) -> Result<Self, AuthorError> {
        self.declares_endpoints = !registration.endpoints.is_empty();
        self.register(methods::PROVIDER_REGISTER, registration)
    }

    /// 绑定独立平台声明及标准模型执行处理器
    ///
    /// # Errors
    /// 未声明平台能力或重复注册时失败
    pub fn provider<F, Fut>(
        self,
        registration: ProviderRegistration,
        handler: F,
    ) -> Result<Self, AuthorError>
    where
        F: Fn(TypedCall<ProviderRequest>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TypedReply<Empty>, PluginFault>> + Send + 'static,
    {
        self.provider_registration(registration)?
            .on(methods::PROVIDER_EXECUTE, handler)
    }

    /// 绑定自定义端点处理器，返回由 [`crate::call::provider::EndpointEvent`] 编码的事件流
    ///
    /// # Errors
    /// 未声明平台能力或重复注册处理器时失败
    pub fn provider_endpoints<F, Fut>(self, handler: F) -> Result<Self, AuthorError>
    where
        F: Fn(TypedCall<EndpointRequest>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TypedReply<Empty>, PluginFault>> + Send + 'static,
    {
        self.on(methods::PROVIDER_SERVE, handler)
    }

    /// 冻结上游适配器声明，执行处理器必须返回事件流
    ///
    /// # Errors
    /// 未声明上游适配器或重复注册时失败
    pub fn upstream_adapter<F, Fut>(
        self,
        registration: UpstreamAdapterRegistration,
        handler: F,
    ) -> Result<Self, AuthorError>
    where
        F: Fn(TypedCall<UpstreamAdapterRequest>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TypedReply<Empty>, PluginFault>> + Send + 'static,
    {
        self.register(methods::UPSTREAM_ADAPTER_REGISTER, registration)?
            .on(methods::UPSTREAM_ADAPTER_EXECUTE, handler)
    }

    /// 冻结直接别名与适配模型目录，随实例配置原子发布
    ///
    /// # Errors
    ///
    /// 未声明模型目录能力或重复注册时失败
    pub fn model_catalog(
        self,
        registration: crate::call::catalog::ModelCatalogRegistrationV2,
    ) -> Result<Self, AuthorError> {
        self.register(methods::MODEL_CATALOG_REGISTER_V2, registration)
    }

    /// 冻结管理页面／路由描述并绑定类型化业务函数
    ///
    /// # Errors
    ///
    /// 未声明管理能力或重复注册时失败
    pub fn management<F, Fut>(
        self,
        registration: ManagementRegistration,
        handler: F,
    ) -> Result<Self, AuthorError>
    where
        F: Fn(TypedCall<ManagementRequest>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TypedReply<ManagementResponse>, PluginFault>> + Send + 'static,
    {
        self.register(methods::MANAGEMENT_REGISTER, registration)?
            .on(methods::MANAGEMENT_HANDLE, handler)
    }

    /// 冻结命令帮助并绑定类型化命令执行函数
    ///
    /// # Errors
    ///
    /// 未声明命令行能力或重复注册时失败
    pub fn command_line<F, Fut>(
        self,
        registration: CommandRegistration,
        handler: F,
    ) -> Result<Self, AuthorError>
    where
        F: Fn(TypedCall<CommandInvocation>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TypedReply<CommandResult>, PluginFault>> + Send + 'static,
    {
        self.register(methods::COMMAND_LINE_REGISTER, registration)?
            .on(methods::COMMAND_LINE_EXECUTE, handler)
    }

    /// 检查声明与实际处理器后生成可交给 `PluginSession::run` 的插件
    ///
    /// # Errors
    ///
    /// 声明缺少处理器时失败
    pub fn build(self) -> Result<ComposedPlugin, AuthorError> {
        validation::validate(&self)?;
        Ok(ComposedPlugin {
            registration: Registration {
                contributes: self.manifest.contributes,
            },
            handlers: self.handlers,
        })
    }

    fn register<R: Clone + Send + Sync + 'static>(
        self,
        method: Method<Empty, R>,
        registration: R,
    ) -> Result<Self, AuthorError> {
        self.on(method, move |_| {
            std::future::ready(Ok(TypedReply::new(registration.clone())))
        })
    }

    fn insert(&mut self, method: &'static str, handler: Handler) -> Result<(), AuthorError> {
        if self.handlers.contains_key(method) {
            return Err(AuthorError::Method(method));
        }
        self.handlers.insert(method, handler);
        Ok(())
    }
}

/// 已校验的业务处理器集合；会话仍负责取消、回调和流控
pub struct ComposedPlugin {
    registration: Registration,
    handlers: BTreeMap<&'static str, Handler>,
}

impl PluginHandler for ComposedPlugin {
    fn call(&self, call: PluginCall) -> CallFuture<'_> {
        Box::pin(async move {
            if call.method == REGISTER_METHOD {
                return self.registration.reply(&call);
            }
            let handler = self.handlers.get(call.method.as_str()).ok_or_else(|| {
                PluginFault::new(ErrorCode::Unsupported, "plugin method is not supported")
            })?;
            handler(call).await
        })
    }
}

impl Registration {
    pub(super) fn reply(&self, call: &PluginCall) -> Result<CallReply, PluginFault> {
        if call.context.stage != Stage::Registration
            || !call.payload.is_empty()
            || !call
                .params
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
        {
            return Err(typed::invalid_input());
        }
        Ok(CallReply::unary(
            serde_json::to_value(self).map_err(|_| typed::invalid_input())?,
            Vec::new(),
        ))
    }
}
