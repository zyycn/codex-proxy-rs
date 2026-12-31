//! 互联授权与分组、模型和请求局部范围的交集

use super::*;
use gateway_core::account::{AccountModelAccess, AccountModelAccessMode};
use gateway_core::routing::{AccountGroupId, RoutingGroupSnapshot};

#[test]
fn shared_scope_intersects_groups_models_and_request_restrictions() {
    let group = AccountGroupId::new("grp_11111111111111111111111111111111").unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    let direct = ProviderAccountId::new("acct_direct").unwrap();
    let forwarded = ProviderAccountId::new("acct_forwarded").unwrap();
    let unshared = ProviderAccountId::new("acct_unshared").unwrap();
    let directory = Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([
        (
            direct.clone(),
            RuntimeAccount::new(provider.clone(), BTreeSet::from([group.clone()]))
                .with_direct_authentication_kind(Some("oauth".into()))
                .with_model_access(
                    AccountModelAccess::new(
                        AccountModelAccessMode::Allowlist,
                        vec!["gpt-5".into()],
                    )
                    .unwrap(),
                ),
        ),
        (
            forwarded.clone(),
            RuntimeAccount::new(provider.clone(), BTreeSet::from([group.clone()])),
        ),
        (
            unshared.clone(),
            RuntimeAccount::new(provider.clone(), BTreeSet::new())
                .with_direct_authentication_kind(Some("oauth".into())),
        ),
    ])));
    let scope = FrozenAccountScope::new(
        directory.clone(),
        ClientRoutingScope::restricted(
            vec![RoutingGroupSnapshot::new(group.clone(), "共享组".into())],
            BTreeSet::from([group]),
            BTreeSet::from([provider]),
        )
        .unwrap(),
    )
    .requiring_groups();
    assert!(scope.allows_model(&direct, "gpt-5"));
    assert!(
        scope
            .groups_for_unidentified_model(&direct)
            .next()
            .is_none()
    );
    assert!(!scope.allows_model(&direct, "unshared-model"));
    assert!(scope.allows(&forwarded));
    assert!(!scope.allows(&unshared));
    assert!(scope.excluded_by_client_groups(&unshared));
    let restricted = scope.restricted_to(&BTreeSet::new(), &BTreeSet::from([forwarded]));
    assert!(!restricted.provider_kinds().is_empty());
    assert!(!restricted.allows(&direct));
    assert!(!restricted.excluded_by_client_groups(&direct));
    assert!(!scope.excluding_account(direct.clone()).allows(&direct));
    assert!(
        !FrozenAccountScope::new(directory, ClientRoutingScope::AllAccounts)
            .requiring_groups()
            .allows(&direct)
    );
}

#[test]
fn feature_filter_keeps_the_model_and_fast_policy_in_the_granting_group() {
    use gateway_core::account::{FastMode, GroupFeature, GroupPermissions};
    let images = AccountGroupId::new("grp_11111111111111111111111111111111").unwrap();
    let chat = AccountGroupId::new("grp_22222222222222222222222222222222").unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    let shared = ProviderAccountId::new("acct_shared").unwrap();
    let other = ProviderAccountId::new("acct_other").unwrap();
    let directory = RuntimeAccountDirectory::new(
        [
            (
                shared.clone(),
                RuntimeAccount::new(provider.clone(), [images.clone(), chat.clone()].into()),
            ),
            (
                other.clone(),
                RuntimeAccount::new(provider.clone(), [chat.clone()].into()),
            ),
        ]
        .into(),
    )
    .with_group_permissions(
        [(
            chat.clone(),
            GroupPermissions {
                image_generation: false,
                ..Default::default()
            },
        )]
        .into(),
    )
    .with_group_model_access(
        [(
            images.clone(),
            AccountModelAccess::new(
                AccountModelAccessMode::Allowlist,
                vec!["image-model".into()],
            )
            .unwrap(),
        )]
        .into(),
    )
    .with_group_fast_modes([(chat.clone(), FastMode::Disabled)].into());
    let scope = Arc::new(FrozenAccountScope::new(
        Arc::new(directory),
        ClientRoutingScope::restricted(
            vec![
                RoutingGroupSnapshot::new(images.clone(), "Images".into()),
                RoutingGroupSnapshot::new(chat.clone(), "Chat".into()),
            ],
            [images.clone(), chat.clone()].into(),
            [provider].into(),
        )
        .unwrap(),
    ));
    assert!(scope.allows_model(&shared, "chat-model"));
    assert!(scope.allows(&other));
    let selected = scope.for_feature(GroupFeature::ImageGeneration).unwrap();
    assert!(!selected.allows(&other));
    assert!(!selected.excluded_by_client_groups(&other));
    assert!(selected.allows_model(&shared, "image-model"));
    assert!(!selected.allows_model(&shared, "chat-model"));
    assert!(
        selected
            .groups_for_model(&shared, "image-model")
            .eq([&images])
    );
    assert!(
        selected
            .groups_for_model(&shared, "chat-model")
            .next()
            .is_none()
    );
    assert!(scope.groups_for_model(&shared, "chat-model").eq([&chat]));
    assert!(
        scope
            .excluding_account(shared.clone())
            .groups_for_model(&shared, "chat-model")
            .next()
            .is_none()
    );
    assert!(!selected.allows_unidentified_model(&shared));
    assert!(
        selected
            .groups_for_unidentified_model(&shared)
            .next()
            .is_none()
    );
    assert!(scope.groups_for_unidentified_model(&shared).eq([&chat]));
    assert!(selected.groups_deny_model(Some("chat-model")));
    assert_eq!(
        selected.fast_mode_for_account(&shared, "image-model"),
        FastMode::Default
    );
    assert_eq!(
        scope.fast_mode_for_account(&shared, "image-model"),
        FastMode::Disabled
    );
    assert_eq!(selected.routing_snapshot(), scope.routing_snapshot());
    assert!(!selected.excluding_account(shared).allows(&other));
}

#[test]
fn frozen_directory_keeps_account_order_and_filters_sparse_restrictions() {
    let provider = ProviderKind::new("openai").unwrap();
    let ids = (0..128)
        .map(|n| ProviderAccountId::new(format!("acct_{n:03}")).unwrap())
        .collect::<Vec<_>>();
    let directory = RuntimeAccountDirectory::new(
        ids.iter()
            .rev()
            .map(|id| {
                (
                    id.clone(),
                    RuntimeAccount::new(provider.clone(), BTreeSet::new()),
                )
            })
            .collect(),
    );
    let scope = FrozenAccountScope::new(Arc::new(directory), ClientRoutingScope::all_accounts());
    assert!(scope.allowed_account_ids().eq(ids.iter()));
    let requested = [
        ids[127].clone(),
        ids[5].clone(),
        ids[48].clone(),
        ProviderAccountId::new("acct_absent").unwrap(),
    ];
    let restricted = scope
        .restricted_to(&BTreeSet::new(), &requested.into())
        .excluding_account(ids[48].clone());
    assert!(restricted.allowed_account_ids().eq([&ids[5], &ids[127]]));
    assert!(scope.allowed_account_ids().eq(ids.iter()));
}
