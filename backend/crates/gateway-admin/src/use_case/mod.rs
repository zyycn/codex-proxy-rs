//! 管理控制面的用例实现

pub mod account_groups;
pub mod account_schedules;
pub mod accounts;
pub mod auth;
pub mod backup;
pub mod client_distribution;
pub mod client_keys;
pub mod credentials;
pub mod import_tasks;
pub mod key_usage;
pub mod observability;
pub mod peer_link;
pub mod plugin_accounts;
pub mod plugin_client_keys;
pub mod plugin_resources;
pub mod plugins;
pub mod proxies;
pub mod settings;
pub mod system;
pub mod usage_data;

mod credential_mutation;
mod error;
mod publication;

use credential_mutation::{
    commit_authorization, commit_credential_refresh, commit_credential_rotation,
    delete_credentials, import_proxy_binding, pending_authorization,
    publish_credentials_and_observe_quota, required_credential, required_plugin_credential,
    validate_authorization_commit, validate_prepared_import, validate_prepared_rotation,
    validate_prepared_rotation_facts,
};
use error::{map_provider_error, map_store_error};
use publication::{
    notify_account_facts_changed, notify_account_unavailable, publish_account_changes,
    publish_committed, publish_deletions,
};

fn validate_delete_ids<'a>(
    ids: impl ExactSizeIterator<Item = &'a str>,
) -> Result<(), crate::model::AdminError> {
    let count = ids.len();
    if !(1..=1000).contains(&count) || ids.collect::<std::collections::HashSet<_>>().len() != count
    {
        return Err(crate::model::AdminError::invalid(
            "请选择 1 至 1000 个不同的项目",
        ));
    }
    Ok(())
}
