//! 验证会话绑定的并发认领、版本比较、过期和存储损坏边界

use std::time::Duration;

use gateway_core::account::ProviderAccountId;
use gateway_core::provider_ports::{
    ProviderAccountAdmission, ProviderSessionAffinityKey, ProviderSessionAffinityPort,
    ProviderSessionBinding, ProviderSessionClaim, ProviderStoreError,
};
use gateway_core::routing::ProviderKind;
use gateway_store::redis::RedisProviderSessionAffinityRepository;
use redis::aio::ConnectionManager;
use uuid::Uuid;

async fn bind(
    repo: &RedisProviderSessionAffinityRepository,
    provider: &ProviderKind,
    key: &ProviderSessionAffinityKey,
    expected: Option<&ProviderSessionBinding>,
    account: &ProviderAccountId,
    ttl: Duration,
) -> Result<Option<ProviderSessionBinding>, ProviderStoreError> {
    let claim = ProviderSessionClaim {
        key,
        expected,
        account,
        ttl,
    };
    if repo
        .admit_account(provider, ProviderAccountAdmission::Session(claim))
        .await?
    {
        repo.load(provider, key).await
    } else {
        Ok(None)
    }
}

#[tokio::test]
async fn concurrent_claims_admit_exactly_one_account() {
    let Some((repo, mut connection, namespace)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let key = ProviderSessionAffinityKey::try_new("secret-session").unwrap();
    let first = ProviderAccountId::new("acct_first").unwrap();
    let second = ProviderAccountId::new("acct_second").unwrap();
    let (a, b) = tokio::join!(
        bind(
            &repo,
            &provider,
            &key,
            None,
            &first,
            Duration::from_secs(60)
        ),
        bind(
            &repo,
            &provider,
            &key,
            None,
            &second,
            Duration::from_secs(60)
        )
    );
    let winners = [a.unwrap(), b.unwrap()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    assert_eq!(winners.len(), 1);
    assert_eq!(
        repo.load(&provider, &key).await.unwrap().as_ref(),
        winners.first()
    );
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{namespace}:*"))
        .query_async(&mut connection)
        .await
        .unwrap();
    assert_eq!(keys.len(), 1);
    assert!(!keys[0].contains("secret-session"));
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&keys[0])
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!((1..=60_000).contains(&ttl));
}

#[tokio::test]
async fn stale_revision_cannot_overwrite_an_account_that_returned_to_the_session() {
    let Some((repo, _, _)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let key = ProviderSessionAffinityKey::try_new("aba-session").unwrap();
    let a = ProviderAccountId::new("acct_a").unwrap();
    let b = ProviderAccountId::new("acct_b").unwrap();
    let ttl = Duration::from_secs(60);
    let first = bind(&repo, &provider, &key, None, &a, ttl)
        .await
        .unwrap()
        .unwrap();
    let second = bind(&repo, &provider, &key, Some(&first), &b, ttl)
        .await
        .unwrap()
        .unwrap();
    let third = bind(&repo, &provider, &key, Some(&second), &a, ttl)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(first.revision(), third.revision());
    assert!(
        bind(&repo, &provider, &key, Some(&first), &b, ttl)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(repo.load(&provider, &key).await.unwrap(), Some(third));
}

#[tokio::test]
async fn renewal_preserves_revision_but_expiration_requires_fresh_claim() {
    let Some((repo, mut connection, namespace)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let key = ProviderSessionAffinityKey::try_new("expired-session").unwrap();
    let a = ProviderAccountId::new("acct_a").unwrap();
    let ttl = Duration::from_secs(60);
    let first = bind(&repo, &provider, &key, None, &a, ttl)
        .await
        .unwrap()
        .unwrap();
    let renewed = bind(&repo, &provider, &key, Some(&first), &a, ttl)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first, renewed);
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{namespace}:*"))
        .query_async(&mut connection)
        .await
        .unwrap();
    let _: bool = redis::cmd("PEXPIRE")
        .arg(&keys[0])
        .arg(0)
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!(
        bind(&repo, &provider, &key, Some(&first), &a, ttl)
            .await
            .unwrap()
            .is_none()
    );
    assert!(repo.load(&provider, &key).await.unwrap().is_none());
    let fresh = bind(&repo, &provider, &key, None, &a, ttl)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(first.revision(), fresh.revision());
}

#[tokio::test]
async fn damaged_binding_is_an_error_and_cannot_be_claimed_as_absent() {
    let Some((repo, mut connection, namespace)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let key = ProviderSessionAffinityKey::try_new("damaged-session").unwrap();
    let a = ProviderAccountId::new("acct_a").unwrap();
    let ttl = Duration::from_secs(60);
    bind(&repo, &provider, &key, None, &a, ttl)
        .await
        .unwrap()
        .unwrap();
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{namespace}:*"))
        .query_async(&mut connection)
        .await
        .unwrap();
    let _: () = redis::cmd("SET")
        .arg(&keys[0])
        .arg("invalid-binding")
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!(repo.load(&provider, &key).await.is_err());
    assert!(
        bind(&repo, &provider, &key, None, &a, ttl)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn round_robin_commits_only_with_the_current_cursor_and_session_version() {
    use gateway_core::policy::ClientApiKeyId;

    let Some((repo, mut connection, namespace)) = affinity_repository().await else {
        return;
    };
    let peer = RedisProviderSessionAffinityRepository::new(connection.clone(), &namespace).unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    let client = ClientApiKeyId::new("client").unwrap();
    let account = ProviderAccountId::new("acct_a").unwrap();
    let key = ProviderSessionAffinityKey::try_new("rr-session").unwrap();
    let other = ProviderSessionAffinityKey::try_new("rr-other").unwrap();
    let claim = ProviderSessionClaim {
        key: &key,
        expected: None,
        account: &account,
        ttl: Duration::from_secs(60),
    };
    let step = |cursor, session| ProviderAccountAdmission::RoundRobin {
        client_key: &client,
        cursor,
        session,
    };
    let first = step(0, Some(claim));
    let (a, b) = tokio::join!(
        repo.admit_account(&provider, first),
        peer.admit_account(&provider, first)
    );
    assert_ne!(a.unwrap(), b.unwrap());
    let winner = repo.load(&provider, &key).await.unwrap().unwrap();
    assert_eq!(winner.account_id(), &account);
    assert!(
        !repo
            .admit_account(&provider, step(1, Some(claim)))
            .await
            .unwrap()
    );
    assert_eq!(
        peer.round_robin_cursor(&provider, &client).await.unwrap(),
        1
    );
    let other_claim = ProviderSessionClaim {
        key: &other,
        ..claim
    };
    assert!(
        !peer
            .admit_account(&provider, step(0, Some(other_claim)))
            .await
            .unwrap()
    );
    assert!(repo.load(&provider, &other).await.unwrap().is_none());
    assert!(peer.admit_account(&provider, step(1, None)).await.unwrap());
    assert_eq!(
        repo.round_robin_cursor(&provider, &client).await.unwrap(),
        2
    );
    for (p, c) in [
        (&provider, ClientApiKeyId::new("other").unwrap()),
        (&ProviderKind::new("xai").unwrap(), client.clone()),
    ] {
        assert_eq!(repo.round_robin_cursor(p, &c).await.unwrap(), 0);
    }
    let leases =
        gateway_store::redis::RedisCredentialLeaseRepository::new(connection.clone(), &namespace)
            .unwrap();
    assert_eq!(
        leases
            .advance_scheduling_cursor(&client, &provider)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        repo.round_robin_cursor(&provider, &client).await.unwrap(),
        2
    );
    let cursor_keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{namespace}:*:session-cursor"))
        .query_async(&mut connection)
        .await
        .unwrap();
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&cursor_keys[0])
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!((1..=86_400_000).contains(&ttl));
    redis::cmd("DEL")
        .arg(&cursor_keys)
        .query_async::<i64>(&mut connection)
        .await
        .unwrap();
    assert_eq!(
        peer.round_robin_cursor(&provider, &client).await.unwrap(),
        0
    );
    assert_eq!(repo.load(&provider, &key).await.unwrap(), Some(winner));

    let fresh = ProviderSessionAffinityKey::try_new("rr-fresh").unwrap();
    let claims = [
        other_claim,
        ProviderSessionClaim {
            key: &fresh,
            ..claim
        },
    ];
    let (a, b) = tokio::join!(
        repo.admit_account(&provider, step(0, Some(claims[0]))),
        peer.admit_account(&provider, step(0, Some(claims[1])))
    );
    let won_first = a.unwrap();
    assert_ne!(won_first, b.unwrap());
    let loser = claims[usize::from(won_first)];
    assert!(repo.load(&provider, loser.key).await.unwrap().is_none());
    assert!(
        repo.admit_account(&provider, step(1, Some(loser)))
            .await
            .unwrap()
    );
    assert_eq!(
        peer.round_robin_cursor(&provider, &client).await.unwrap(),
        2
    );
}

async fn affinity_repository() -> Option<(
    RedisProviderSessionAffinityRepository,
    ConnectionManager,
    String,
)> {
    let redis_url = crate::support::test_env("CPR_TEST_REDIS_URL")?;
    let connection = redis::Client::open(redis_url)
        .unwrap()
        .get_connection_manager()
        .await
        .unwrap();
    let namespace = format!("gateway-store-affinity-test-{}", Uuid::new_v4());
    let repository =
        RedisProviderSessionAffinityRepository::new(connection.clone(), &namespace).unwrap();
    Some((repository, connection, namespace))
}

#[tokio::test]
async fn turn_alias_cannot_be_reassigned_and_follows_session_migration() {
    let Some((repo, _, _)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let turn = ProviderSessionAffinityKey::try_new("client-turn").unwrap();
    let session = ProviderSessionAffinityKey::try_new("client-session").unwrap();
    let other = ProviderSessionAffinityKey::try_new("other-session").unwrap();
    let a = ProviderAccountId::new("acct_a").unwrap();
    let b = ProviderAccountId::new("acct_b").unwrap();
    let ttl = Duration::from_secs(60);
    let alias = gateway_core::provider_ports::ProviderSessionAlias {
        root_session_key: None,
        session_key: session.clone(),
        follow_only: true,
    };
    let other_alias = gateway_core::provider_ports::ProviderSessionAlias {
        root_session_key: None,
        session_key: other,
        follow_only: true,
    };
    assert!(
        repo.bind_alias(&provider, &turn, &alias, ttl)
            .await
            .unwrap()
    );
    assert!(
        !repo
            .bind_alias(&provider, &turn, &other_alias, ttl)
            .await
            .unwrap()
    );
    let different_role = gateway_core::provider_ports::ProviderSessionAlias {
        root_session_key: None,
        session_key: session.clone(),
        follow_only: false,
    };
    assert!(
        !repo
            .bind_alias(&provider, &turn, &different_role, ttl)
            .await
            .unwrap()
    );
    let first = bind(&repo, &provider, &session, None, &a, ttl)
        .await
        .unwrap()
        .unwrap();
    bind(&repo, &provider, &session, Some(&first), &b, ttl)
        .await
        .unwrap()
        .unwrap();
    let target = repo.load_alias(&provider, &turn).await.unwrap().unwrap();
    assert!(target.follow_only);
    assert_eq!(
        repo.load(&provider, &target.session_key)
            .await
            .unwrap()
            .unwrap()
            .account_id(),
        &b
    );
}

#[tokio::test]
async fn child_turn_alias_preserves_root_identity_without_allowing_reassignment() {
    let Some((repo, _, _)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let turn = ProviderSessionAffinityKey::try_new("child-turn").unwrap();
    let alias = gateway_core::provider_ports::ProviderSessionAlias {
        session_key: ProviderSessionAffinityKey::try_new("child-session").unwrap(),
        root_session_key: Some(ProviderSessionAffinityKey::try_new("root-session").unwrap()),
        follow_only: false,
    };
    let ttl = Duration::from_secs(60);
    assert!(
        repo.bind_alias(&provider, &turn, &alias, ttl)
            .await
            .unwrap()
    );
    assert_eq!(
        repo.load_alias(&provider, &turn).await.unwrap(),
        Some(alias.clone())
    );
    let changed = gateway_core::provider_ports::ProviderSessionAlias {
        root_session_key: Some(ProviderSessionAffinityKey::try_new("other-root").unwrap()),
        ..alias
    };
    assert!(
        !repo
            .bind_alias(&provider, &turn, &changed, ttl)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn binding_and_turn_alias_can_renew_beyond_one_day_and_shorten_without_scanning() {
    let Some((repo, mut connection, namespace)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let session = ProviderSessionAffinityKey::try_new("long-session").unwrap();
    let turn = ProviderSessionAffinityKey::try_new("long-turn").unwrap();
    let account = ProviderAccountId::new("acct_long").unwrap();
    let alias = gateway_core::provider_ports::ProviderSessionAlias {
        session_key: session.clone(),
        root_session_key: None,
        follow_only: false,
    };
    let mut binding = None;
    for hours in [24, 168, 720, 1] {
        let ttl = Duration::from_secs(hours * 3600);
        binding = bind(&repo, &provider, &session, binding.as_ref(), &account, ttl)
            .await
            .unwrap();
        assert!(binding.is_some());
        assert!(
            repo.bind_alias(&provider, &turn, &alias, ttl)
                .await
                .unwrap()
        );
        let keys: Vec<String> = redis::cmd("KEYS")
            .arg(format!("{namespace}:*"))
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(keys.len(), 2);
        for key in keys {
            let remaining: u64 = redis::cmd("PTTL")
                .arg(key)
                .query_async(&mut connection)
                .await
                .unwrap();
            let expected = hours * 3600 * 1000;
            assert!(
                (expected - 5000..=expected).contains(&remaining),
                "{remaining} vs {expected}"
            );
        }
    }
    for ttl in [Duration::ZERO, Duration::from_secs(721 * 3600)] {
        assert!(
            bind(&repo, &provider, &session, binding.as_ref(), &account, ttl)
                .await
                .is_err()
        );
        assert!(
            repo.bind_alias(&provider, &turn, &alias, ttl)
                .await
                .is_err()
        );
    }
    assert_eq!(repo.load(&provider, &session).await.unwrap(), binding);
}

#[tokio::test]
async fn resource_confirmation_preserves_admission_ttl_and_cannot_revive_old_state() {
    use gateway_core::provider_ports::ResourceUpdate::*;
    let Some((repo, mut connection, namespace)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let key = ProviderSessionAffinityKey::try_new("private-file-ref").unwrap();
    let peer = RedisProviderSessionAffinityRepository::new(connection.clone(), &namespace).unwrap();
    let before = b"unconfirmed";
    let after = b"confirmed";
    let ttl = Duration::from_hours(2);
    assert!(
        repo.resources()
            .update_resource(&provider, &key, Create { value: before, ttl })
            .await
            .unwrap()
    );
    let remote = peer.resources();
    assert_eq!(
        remote
            .load_resource(&provider, &key)
            .await
            .unwrap()
            .unwrap(),
        before
    );
    assert!(
        !remote
            .update_resource(
                &provider,
                &key,
                Create {
                    value: b"unrelated",
                    ttl
                }
            )
            .await
            .unwrap()
    );
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{namespace}:*"))
        .query_async(&mut connection)
        .await
        .unwrap();
    assert_eq!(keys.len(), 1);
    assert!(!keys[0].contains("private-file-ref"));
    let changed = Duration::from_hours(9);
    assert!(
        remote
            .update_resource(
                &provider,
                &key,
                Touch {
                    expected: before,
                    ttl: changed
                }
            )
            .await
            .unwrap()
    );
    assert!(
        remote
            .update_resource(
                &provider,
                &key,
                Replace {
                    expected: before,
                    value: after
                }
            )
            .await
            .unwrap()
    );
    assert!(
        !remote
            .update_resource(
                &provider,
                &key,
                Touch {
                    expected: before,
                    ttl
                }
            )
            .await
            .unwrap()
    );
    let ms: u64 = redis::cmd("PTTL")
        .arg(&keys[0])
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!((32_390_000..=32_400_000).contains(&ms));
    assert_eq!(
        repo.resources()
            .load_resource(&provider, &key)
            .await
            .unwrap()
            .unwrap(),
        after
    );
    redis::cmd("PEXPIRE")
        .arg(&keys[0])
        .arg(0)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    assert!(
        !remote
            .update_resource(
                &provider,
                &key,
                Replace {
                    expected: after,
                    value: before
                }
            )
            .await
            .unwrap()
    );
    assert!(
        remote
            .load_resource(&provider, &key)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn resource_lease_is_exclusive_across_instances_and_fences_stale_releases() {
    use gateway_core::provider_ports::ResourceUpdate::*;
    let Some((repo, mut connection, namespace)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let key = ProviderSessionAffinityKey::try_new("live-call-ref").unwrap();
    let peer = RedisProviderSessionAffinityRepository::new(connection.clone(), &namespace).unwrap();
    let (a, b) = (repo.resources(), peer.resources());
    let expected = b"session-v1";
    let ttl = Duration::from_hours(6);
    let lease = Duration::from_secs(30);
    assert!(
        a.update_resource(
            &provider,
            &key,
            Create {
                value: expected,
                ttl
            }
        )
        .await
        .unwrap()
    );
    let (first, second) = tokio::join!(
        a.update_resource(
            &provider,
            &key,
            Claim {
                expected,
                token: "a",
                ttl,
                lease
            }
        ),
        b.update_resource(
            &provider,
            &key,
            Claim {
                expected,
                token: "b",
                ttl,
                lease
            }
        )
    );
    let won = first.unwrap();
    assert_ne!(won, second.unwrap());
    let token = if won { "a" } else { "b" };
    assert!(
        a.update_resource(
            &provider,
            &key,
            Renew {
                expected,
                token,
                ttl,
                lease
            }
        )
        .await
        .unwrap()
    );
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{namespace}:*:lease"))
        .query_async(&mut connection)
        .await
        .unwrap();
    assert_eq!(keys.len(), 1);
    redis::cmd("PEXPIRE")
        .arg(&keys[0])
        .arg(0)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    assert!(
        b.update_resource(
            &provider,
            &key,
            Claim {
                expected,
                token: "reconnected",
                ttl,
                lease
            }
        )
        .await
        .unwrap()
    );
    assert!(
        !a.update_resource(
            &provider,
            &key,
            Release {
                expected,
                token,
                ttl
            }
        )
        .await
        .unwrap()
    );
    assert!(
        !a.update_resource(
            &provider,
            &key,
            Renew {
                expected,
                token,
                ttl,
                lease
            }
        )
        .await
        .unwrap()
    );
    assert!(
        b.update_resource(
            &provider,
            &key,
            Release {
                expected,
                token: "reconnected",
                ttl
            }
        )
        .await
        .unwrap()
    );
    assert!(
        a.update_resource(
            &provider,
            &key,
            Claim {
                expected,
                token: "active",
                ttl,
                lease
            }
        )
        .await
        .unwrap()
    );
    assert!(
        b.update_resource(&provider, &key, Remove { expected })
            .await
            .unwrap()
    );
    assert!(
        !a.update_resource(
            &provider,
            &key,
            Renew {
                expected,
                token: "active",
                ttl,
                lease
            }
        )
        .await
        .unwrap()
    );
    assert!(
        b.update_resource(
            &provider,
            &key,
            Create {
                value: b"session-v2",
                ttl
            }
        )
        .await
        .unwrap()
    );
    assert!(
        !a.update_resource(&provider, &key, Remove { expected })
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn resource_counter_accepts_the_maximum_ttl_on_create_and_replacement() {
    use gateway_core::account::MAX_SESSION_AFFINITY_TTL;
    use gateway_core::provider_ports::ProviderStoreErrorKind;
    use gateway_core::provider_ports::ResourceUpdate::{Create, ReplaceWithTtl};

    let Some((repo, _, _)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let key = ProviderSessionAffinityKey::try_new("dial-sequence").unwrap();
    let store = repo.resources();
    let first = 1_u64.to_be_bytes();
    let second = 2_u64.to_be_bytes();
    for (ttl, accepted) in [
        (MAX_SESSION_AFFINITY_TTL * 3, false),
        (MAX_SESSION_AFFINITY_TTL, true),
    ] {
        for update in [
            Create { value: &first, ttl },
            ReplaceWithTtl {
                expected: &first,
                value: &second,
                ttl,
            },
        ] {
            let result = store.update_resource(&provider, &key, update).await;
            if accepted {
                assert!(result.unwrap());
            } else {
                assert_eq!(
                    result.unwrap_err().kind(),
                    ProviderStoreErrorKind::InvalidData
                );
            }
        }
    }
    assert_eq!(
        store.load_resource(&provider, &key).await.unwrap().unwrap(),
        second
    );
}

#[tokio::test]
async fn resource_replacement_changes_lifetime_only_for_the_expected_snapshot() {
    use gateway_core::provider_ports::ResourceUpdate::{Create, ReplaceWithTtl};
    let Some((repo, mut connection, namespace)) = affinity_repository().await else {
        return;
    };
    let provider = ProviderKind::new("openai").unwrap();
    let key = ProviderSessionAffinityKey::try_new("expiring-resource").unwrap();
    let store = repo.resources();
    let write = |update| store.update_resource(&provider, &key, update);
    assert!(
        write(Create {
            value: b"before",
            ttl: Duration::from_hours(1)
        })
        .await
        .unwrap()
    );
    assert!(
        write(ReplaceWithTtl {
            expected: b"before",
            value: b"current",
            ttl: Duration::from_secs(90)
        })
        .await
        .unwrap()
    );
    assert!(
        !write(ReplaceWithTtl {
            expected: b"before",
            value: b"late",
            ttl: Duration::from_hours(1)
        })
        .await
        .unwrap()
    );
    assert_eq!(
        store.load_resource(&provider, &key).await.unwrap().unwrap(),
        b"current"
    );
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{namespace}:*"))
        .query_async(&mut connection)
        .await
        .unwrap();
    assert_eq!(keys.len(), 1);
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&keys[0])
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!((85_000..=90_000).contains(&ttl));
}
