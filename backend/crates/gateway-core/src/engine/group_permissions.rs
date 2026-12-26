//! Key 绑定分组的功能权限在请求入口与上游发送前生效

use crate::{
    account::{GroupFeature, ProviderAccountId, scope::FrozenAccountScope},
    engine::middleware::MiddlewareHeader,
    error::DeniedGroupFeature,
    operation::Operation,
};
use std::sync::Arc;

impl From<GroupFeature> for DeniedGroupFeature {
    fn from(feature: GroupFeature) -> Self {
        match feature {
            GroupFeature::ImageGeneration => Self::ImageGeneration,
            GroupFeature::CollaborativeSubagents => Self::CollaborativeSubagents,
            GroupFeature::Sound => Self::Sound,
            GroupFeature::VideoUnderstanding => Self::VideoUnderstanding,
            GroupFeature::Live => Self::Live,
            GroupFeature::Transcription => Self::Transcription,
        }
    }
}

pub(super) fn scope_for_operation(
    scope: &Arc<FrozenAccountScope>,
    operation: &Operation,
    headers: &[MiddlewareHeader],
    selected: Option<(&ProviderAccountId, Option<&str>)>,
) -> Result<Arc<FrozenAccountScope>, DeniedGroupFeature> {
    if !scope.needs_generation_filter() {
        return Ok(Arc::clone(scope));
    }
    let mut scope = Arc::clone(scope);
    let mut require = |feature| -> Result<(), DeniedGroupFeature> {
        if scope.common_permissions().allows(feature) {
            return Ok(());
        }
        let narrowed = scope.for_feature(feature)?;
        if let Some((id, model)) = selected {
            let allowed = match model {
                Some(model) => narrowed.allows_model(id, model),
                None => narrowed.allows_unidentified_model(id),
            };
            if !allowed {
                return Err(feature.into());
            }
        }
        scope = Arc::new(narrowed);
        Ok(())
    };
    if operation.image_generation_requested() {
        require(GroupFeature::ImageGeneration)?;
    }
    if let Operation::Generate(request) = operation
        && request.protocol_payload().protocol() == gateway_protocol::openai::OPENAI_PROTOCOL
    {
        let payload = request.protocol_payload();
        let header = |name: &str| {
            headers
                .iter()
                .find(|header| header.name().eq_ignore_ascii_case(name))
                .and_then(|header| std::str::from_utf8(header.value()).ok())
        };
        if gateway_protocol::openai::codex::collaboration_subagent_requested(
            payload.body(),
            payload.context(),
            header,
        ) {
            require(GroupFeature::CollaborativeSubagents)?;
        }
    }
    Ok(scope)
}
