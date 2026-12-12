//! OpenAI 凭据管理、授权、目录与额度的测试入口

mod admin;
mod catalog;
mod contract;
mod cookie;
mod oauth;
mod profile_statistics;
mod quota;
mod refresh;
mod siwc;
mod token_client;
mod types;

fn grouped_scope(
    accounts: &[&gateway_core::account::ProviderAccount],
) -> gateway_core::routing::FrozenAccountScope {
    use gateway_core::routing::{
        AccountGroupId, ClientRoutingScope, FrozenAccountScope, ProviderKind, RoutingGroupSnapshot,
        RuntimeAccount, RuntimeAccountDirectory,
    };
    use std::{collections::BTreeSet, sync::Arc};
    let group = AccountGroupId::new("grp_11111111111111111111111111111111").unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    let directory = accounts
        .iter()
        .map(|account| {
            (
                account.id().clone(),
                RuntimeAccount::new(provider.clone(), BTreeSet::from([group.clone()]))
                    .with_model_access(account.model_access().clone()),
            )
        })
        .collect();
    FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(directory)),
        ClientRoutingScope::restricted(
            vec![RoutingGroupSnapshot::new(group.clone(), "local".into())],
            BTreeSet::from([group]),
            BTreeSet::from([provider]),
        )
        .unwrap(),
    )
}
