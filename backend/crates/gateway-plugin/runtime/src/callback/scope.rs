//! 插件调用的权限作用域、子调用上下文与出站副作用观测

use std::sync::{Arc, Mutex, Weak};

use gateway_core::{
    account::OutboundProxy, engine::nested::ExecutionEffects, upstream::UpstreamSendState,
};
use gateway_plugin_sdk::{CallContext, Stage};

pub(crate) use gateway_core::engine::extensions::InvocationOrigin as InvocationContext;

/// 一次回调的调用链、账号与网络事实，由操作持有到完成
pub(crate) struct CallbackScope {
    pub(super) origin: Option<InvocationContext>,
    pub(super) request_body_limit: Option<usize>,
    stage: Stage,
    account_id: Option<String>,
    credential_revision: Option<u64>,
    pub(super) proxy: Option<OutboundProxy>,
    pub(super) extension_scope: gateway_core::engine::extensions::ExtensionCallScope,
    pub(super) execution_effects: Option<Arc<ExecutionEffects>>,
    pub(super) settings: Option<gateway_core::routing::request_settings::RequestSettings>,
    pub(super) upstream: Option<Arc<super::upstream::ManagedUpstream>>,
    pub(super) endpoint: Option<Box<super::endpoint::EndpointInput>>,
}

impl CallbackScope {
    pub(super) fn observe_dispatch(&self) {
        // 子路由、公开服务及其插件都可能提交副作用，父执行不能再按 Provider 的 not_sent 透明重放
        if let Some(effects) = &self.execution_effects {
            effects.observe();
        }
    }

    pub(super) fn check_child_depth(
        &self,
        instance_id: &str,
    ) -> Result<(), gateway_plugin_sdk::PluginFault> {
        // 上游适配器在进入回调前已登记当前实例；主动子调用沿用该集合
        if self.extension_scope.contains(instance_id) {
            return Ok(());
        }
        if self.extension_scope.len()
            >= gateway_core::engine::extensions::ExtensionCallScope::MAXIMUM_DEPTH
        {
            return Err(gateway_plugin_sdk::PluginFault::new(
                gateway_plugin_sdk::ErrorCode::Capacity,
                "child call depth exceeded",
            ));
        }
        Ok(())
    }

    pub(super) fn new(context: &CallContext, proxy: Option<OutboundProxy>) -> Self {
        Self {
            origin: None,
            request_body_limit: None,
            stage: context.stage,
            account_id: context.account_id.clone(),
            credential_revision: context.credential_revision,
            proxy,
            extension_scope: Default::default(),
            execution_effects: None,
            settings: None,
            upstream: None,
            endpoint: None,
        }
    }

    pub(super) fn for_call(context: &CallContext) -> Self {
        Self::new(context, None)
    }

    pub(super) fn with_execution_effects(mut self, effects: Arc<ExecutionEffects>) -> Self {
        self.execution_effects = Some(effects);
        self
    }

    pub(super) fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    pub(super) const fn credential_revision(&self) -> Option<u64> {
        self.credential_revision
    }

    pub(super) fn authorizes(&self, context: &CallContext) -> bool {
        context.stage == self.stage
            && context.account_id == self.account_id
            && context.credential_revision == self.credential_revision
    }

    pub(super) fn start_upstream(
        &self,
        purpose: Option<gateway_plugin_sdk::call::upstream_adapter::UpstreamPathPurpose>,
    ) -> HttpAttempt {
        let inference = purpose
            == Some(gateway_plugin_sdk::call::upstream_adapter::UpstreamPathPurpose::Inference);
        if let Some(managed) = &self.upstream {
            managed.replay.start(inference);
        }
        HttpAttempt(Arc::new(HttpAttemptObservation {
            effects: if inference {
                None
            } else {
                self.execution_effects.clone()
            },
            upstream: self
                .upstream
                .as_ref()
                .map(|managed| Arc::clone(&managed.send_state)),
            completed: Mutex::new(false),
            replay: self
                .upstream
                .as_ref()
                .map(|managed| Arc::clone(&managed.replay)),
        }))
    }
}

pub(super) struct HttpAttempt(Arc<HttpAttemptObservation>);

pub(super) struct HttpAttemptObservation {
    effects: Option<Arc<ExecutionEffects>>,
    completed: Mutex<bool>,
    upstream: Option<Arc<super::upstream::SendWatermark>>,
    replay: Option<Arc<super::replay::HttpReplay>>,
}

impl HttpAttempt {
    pub(super) fn pending(&self) -> Weak<HttpAttemptObservation> {
        Arc::downgrade(&self.0)
    }

    pub(super) fn finish(self, observed: UpstreamSendState) {
        self.0.finish(observed);
    }

    pub(super) fn finish_http(self, observed: UpstreamSendState, status: Option<u16>) {
        self.0.finish_http(observed, status);
    }
}

impl HttpAttemptObservation {
    pub(super) fn finish(&self, observed: UpstreamSendState) {
        self.finish_http(observed, None);
    }

    fn finish_http(&self, observed: UpstreamSendState, status: Option<u16>) {
        let mut completed = self
            .completed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *completed {
            return;
        }
        if let Some(upstream) = &self.upstream {
            upstream.observe(observed);
        }
        if let Some(replay) = &self.replay {
            replay.finish(status.filter(|_| observed == UpstreamSendState::Sent));
        }
        if observed != UpstreamSendState::NotSent
            && let Some(effects) = &self.effects
        {
            effects.observe();
        }
        *completed = true;
    }
}

impl Drop for HttpAttempt {
    fn drop(&mut self) {
        // HTTP future 被取消时无法证明上游未接收；通知 Core 收紧重放判断
        self.0.finish(UpstreamSendState::Ambiguous);
    }
}
