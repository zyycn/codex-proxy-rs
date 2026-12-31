//! 将清单与实例绑定一次编译为各执行入口使用的计划

use std::collections::BTreeSet;

use gateway_admin::model::{AdminError, plugins::instances::PluginCapabilityBinding};
use gateway_plugin_sdk::{BindingKind, Capability, Manifest, Stage};
use serde::{Deserialize, de::IntoDeserializer};

use crate::adapter::{
    frontend_authentication, observer,
    scope::{BindingScope, BoundStage},
};

#[derive(Default)]
pub(super) struct BindingPlan {
    pub(super) authentication: Option<frontend_authentication::CompiledBinding>,
    pub(super) observer: Option<observer::CompiledBindings>,
    pub(super) policies: Vec<BoundStage>,
    pub(super) middleware: Vec<BoundStage>,
    pub(super) upstream: Option<BindingScope>,
}

impl BindingPlan {
    pub(super) fn compile(
        manifest: &Manifest,
        bindings: &[PluginCapabilityBinding],
    ) -> Result<Self, AdminError> {
        let mut plan = Self::default();
        let mut seen = BTreeSet::new();
        for binding in bindings {
            let (&capability, declaration) = manifest
                .contributes
                .iter()
                .find(|(_, declaration)| declaration.id == binding.contribution)
                .ok_or_else(|| AdminError::invalid("插件绑定引用了未声明的贡献项"))?;
            let kind = capability.binding_kind();
            let stage = Stage::deserialize(binding.stage.as_str().into_deserializer())
                .map_err(|_: serde::de::value::Error| AdminError::invalid("插件调用阶段不合法"))?;
            if !capability.allowed_stages().contains(&stage)
                || !declaration.stages.contains(&stage)
                || (kind != BindingKind::Observer && !seen.insert((capability, stage)))
            {
                return Err(AdminError::invalid("插件能力或阶段未声明，或者重复绑定"));
            }
            if kind != BindingKind::Observer && binding.event.is_some() {
                return Err(AdminError::invalid("事件订阅只能用于观察绑定"));
            }
            if kind != BindingKind::Authentication && !binding.identity_bindings.is_empty() {
                return Err(AdminError::invalid("身份映射只能用于客户端认证绑定"));
            }
            match kind {
                BindingKind::Registration => {
                    return Err(AdminError::invalid(
                        "目录、管理、命令行与维护随实例注册，不支持请求级绑定",
                    ));
                }
                BindingKind::Authentication => {
                    plan.authentication = Some(frontend_authentication::compile_binding(binding)?);
                }
                BindingKind::Observer => {
                    observer::bind(&mut plan.observer, binding)?;
                }
                BindingKind::Request => {
                    let bound = BoundStage::compile(stage, binding)?;
                    match capability {
                        Capability::Middleware => plan.middleware.push(bound),
                        Capability::UpstreamAdapter => plan.upstream = Some(bound.scope),
                        Capability::ModelRouter
                        | Capability::RetryPolicy
                        | Capability::Scheduler => plan.policies.push(bound),
                        _ => return Err(AdminError::invalid("插件请求绑定能力无效")),
                    }
                }
            }
        }
        Ok(plan)
    }
}
