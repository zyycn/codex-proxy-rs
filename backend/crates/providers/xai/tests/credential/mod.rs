//! xAI OAuth、凭据持久化、刷新与选号的测试入口

use std::sync::Arc;

use provider_xai::GrokCredentialRepository;

use crate::support::{MemoryProviderAccountStore, create_input, seed_input};

mod authorization_code;
mod catalog;
mod client;
mod config;
mod contract;
mod discovery;
mod import;
mod oidc_verifier;
mod pkce;
mod quota;
mod refresh;
mod repository;
mod selector;
mod token;
mod verification;

async fn repository_with_accounts(
    suffixes: &[(&str, &str)],
) -> (Arc<MemoryProviderAccountStore>, GrokCredentialRepository) {
    let store = MemoryProviderAccountStore::shared();
    let repository = GrokCredentialRepository::new(store.clone());
    for (suffix, subject) in suffixes {
        seed_input(&store, &create_input(suffix, subject))
            .await
            .expect("create account");
    }
    (store, repository)
}
