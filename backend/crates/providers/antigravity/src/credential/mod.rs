//! OAuth 流程、账号凭据与文件导入导出

pub(crate) mod api_key;
mod authorization;
pub(crate) mod catalog;
mod documents;
mod failure;
pub(crate) use failure::record_account_failure;
mod model_groups;
pub(crate) mod oauth;
mod query;
pub(crate) mod quota;
mod refresh;
mod service;
mod settings;
pub(crate) use authorization::AuthorizationService;
pub(crate) use oauth::{GoogleOAuth, Material};
pub(crate) use service::{Authentication, CredentialService};
