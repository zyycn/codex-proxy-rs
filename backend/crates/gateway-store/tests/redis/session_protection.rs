//! 会话保护并发计数、延迟成功、身份隔离与自动解冻

use gateway_core::{
    engine::session_protection::{
        SessionFailureLimits, SessionProtectionKey, SessionProtectionState, SessionProtectionStore,
    },
    policy::ClientApiKeyId,
};
use gateway_store::redis::RedisSessionProtectionRepository;
use std::time::Duration;
use uuid::Uuid;

async fn repository() -> Option<RedisSessionProtectionRepository> {
    let url = crate::support::test_env("CPR_TEST_REDIS_URL")?;
    let client = redis::Client::open(url).unwrap();
    let connection = client.get_connection_manager().await.unwrap();
    Some(
        RedisSessionProtectionRepository::new(connection, &format!("test-{}", Uuid::new_v4()))
            .unwrap(),
    )
}

fn key(client: &str, session: &str, revision: u64) -> SessionProtectionKey {
    SessionProtectionKey {
        client_key_id: ClientApiKeyId::new(client).unwrap(),
        session_id: session.to_owned(),
        revision,
    }
}

const LIMITS: SessionFailureLimits = SessionFailureLimits {
    threshold: 3,
    window: Duration::from_secs(1),
    duration: Duration::from_secs(1),
};

#[tokio::test]
async fn concurrent_failures_freeze_once_and_late_feedback_cannot_extend_or_clear() {
    let Some(store) = repository().await else {
        return;
    };
    let target = key("client", "one", 1);
    let versions = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    let results =
        futures::future::join_all(versions.map(|version| store.failure(&target, version, LIMITS)))
            .await;
    assert_eq!(
        results
            .into_iter()
            .filter(|r| matches!(r, Ok(true)))
            .count(),
        1
    );
    let SessionProtectionState::Frozen(before) = store.load(&target).await.unwrap() else {
        panic!()
    };
    for other in [
        key("client", "two", 1),
        key("other", "one", 1),
        key("client", "one", 2),
    ] {
        assert!(matches!(
            store.load(&other).await.unwrap(),
            SessionProtectionState::Active { last_failure: None }
        ));
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        store
            .failure(&target, Uuid::new_v4(), LIMITS)
            .await
            .unwrap()
    );
    store.success(&target, versions[0]).await.unwrap();
    let SessionProtectionState::Frozen(after) = store.load(&target).await.unwrap() else {
        panic!()
    };
    assert!(after < before && after <= Duration::from_millis(970));
    tokio::time::sleep(after + Duration::from_millis(25)).await;
    assert!(matches!(
        store.load(&target).await.unwrap(),
        SessionProtectionState::Active { last_failure: None }
    ));
}

#[tokio::test]
async fn only_observed_counter_can_be_cleared_and_matching_failures_renew_the_window() {
    let Some(store) = repository().await else {
        return;
    };
    let target = key("client", "one", 1);
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    assert!(!store.failure(&target, a, LIMITS).await.unwrap());
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!store.failure(&target, b, LIMITS).await.unwrap());
    store.success(&target, a).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        matches!(store.load(&target).await.unwrap(), SessionProtectionState::Active { last_failure: Some(id) } if id == b)
    );
    store.success(&target, b).await.unwrap();
    assert!(matches!(
        store.load(&target).await.unwrap(),
        SessionProtectionState::Active { last_failure: None }
    ));
    assert!(!store.failure(&target, a, LIMITS).await.unwrap());
    tokio::time::sleep(Duration::from_millis(1050)).await;
    assert!(matches!(
        store.load(&target).await.unwrap(),
        SessionProtectionState::Active { last_failure: None }
    ));
}
