//! 作者清单与处理器校验，状态迁移独立于能力声明

use super::{AuthorError, Method, PluginBuilder, methods};
use crate::Manifest;

pub(super) fn declared<P, R>(manifest: &Manifest, method: Method<P, R>) -> bool {
    match method.capability {
        Some(capability) => manifest.contributes.contains_key(&capability),
        None => method.name() == methods::STATE_MIGRATE.name() && has_migrations(manifest),
    }
}

pub(super) fn validate(builder: &PluginBuilder) -> Result<(), AuthorError> {
    let migration = has_migrations(&builder.manifest).then_some(methods::STATE_MIGRATE.name());
    for name in builder
        .manifest
        .contributes
        .keys()
        .copied()
        .flat_map(methods::required)
        .copied()
        .chain(migration)
    {
        // 静态声明的端点必须能分派，动态注册也可只绑定端点处理器
        let name = if name == methods::PROVIDER_EXECUTE.name()
            && (builder.declares_endpoints
                || builder
                    .handlers
                    .contains_key(methods::PROVIDER_SERVE.name()))
        {
            methods::PROVIDER_SERVE.name()
        } else {
            name
        };
        if !builder.handlers.contains_key(name) {
            return Err(AuthorError::MissingMethod(name));
        }
    }
    Ok(())
}

fn has_migrations(manifest: &Manifest) -> bool {
    manifest
        .state
        .iter()
        .any(|namespace| !namespace.migrates_from.is_empty())
}
