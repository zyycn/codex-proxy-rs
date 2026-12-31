//! 作者清单与处理器校验，状态迁移独立于能力声明

use super::{AuthorError, Handler, Method, methods};
use crate::Manifest;
use std::collections::BTreeMap;

pub(super) fn declared<P, R>(manifest: &Manifest, method: Method<P, R>) -> bool {
    match method.capability {
        Some(capability) => manifest.contributes.contains_key(&capability),
        None => method.name() == methods::STATE_MIGRATE.name() && has_migrations(manifest),
    }
}

pub(super) fn validate(
    manifest: &Manifest,
    handlers: &BTreeMap<&'static str, Handler>,
) -> Result<(), AuthorError> {
    let migration = has_migrations(manifest).then_some(methods::STATE_MIGRATE.name());
    for name in manifest
        .contributes
        .keys()
        .copied()
        .flat_map(methods::required)
        .copied()
        .chain(migration)
    {
        if !handlers.contains_key(name) {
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
