//! 将清单与实例绑定一次编译为各执行入口使用的计划

use std::collections::BTreeSet;

use gateway_admin::model::{
    AdminError, plugins::instances::PluginCapabilityBinding, problem::RuntimeError,
};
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
                .ok_or(RuntimeError::ContributionMissing)?;
            let kind = capability.binding_kind();
            let stage = Stage::deserialize(binding.stage.as_str().into_deserializer())
                .map_err(|_: serde::de::value::Error| RuntimeError::InvalidStage)?;
            if !capability.allowed_stages().contains(&stage)
                || !declaration.stages.contains(&stage)
                || (kind != BindingKind::Observer && !seen.insert((capability, stage)))
            {
                return Err(RuntimeError::InvalidBinding.into());
            }
            if kind != BindingKind::Observer && binding.event.is_some() {
                return Err(RuntimeError::ObservationRequired.into());
            }
            if kind != BindingKind::Authentication && !binding.identity_bindings.is_empty() {
                return Err(RuntimeError::AuthBindingRequired.into());
            }
            match kind {
                BindingKind::Registration => {
                    return Err(RuntimeError::InstanceBindingRequired.into());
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
                        _ => return Err(RuntimeError::InvalidRequestBinding.into()),
                    }
                }
            }
        }
        Ok(plan)
    }
}
