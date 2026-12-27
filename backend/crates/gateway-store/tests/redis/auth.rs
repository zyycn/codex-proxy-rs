//! 验证 Redis 认证会话的续期、撤销、固定有效期与原子限流

use std::time::Duration;

use chrono::Utc;
use gateway_store::StoreError;
use gateway_store::redis::{
    AuthSessionRecord, AuthStateRepository, RedisAuthStateRepository, SessionSubjectRecord,
};
use redis::aio::ConnectionManager;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn fixed_sessions_keep_only_bound_identity_and_expire_at_the_requested_time() {
    let Some((repository, mut connection, namespace)) = auth_repository().await else {
        return;
    };
    let session_id = "session-real-secret-id";
    for subject in [
        json!({"type": "key", "client_key_id": "key-42"}),
        json!({
            "type": "admin",
            "admin_user_id": "default-admin",
            "credential_fingerprint": "test-password-fingerprint",
        }),
    ] {
        let session = AuthSessionRecord {
            subject: serde_json::from_value(subject.clone()).unwrap(),
            renewal: None,
            absolute_expires_at: None,
            expires_at: Utc::now() + chrono::Duration::seconds(60),
        };
        repository
            .store_session(session_id, &session)
            .await
            .unwrap();
        assert_eq!(
            repository.load_session(session_id).await.unwrap(),
            Some(session.clone())
        );

        let keys = redis::cmd("KEYS")
            .arg(format!("{namespace}:*"))
            .query_async::<Vec<String>>(&mut connection)
            .await
            .expect("list isolated session keys");
        assert_eq!(keys.len(), 1);
        let key = &keys[0];
        assert!(!key.contains(session_id));
        assert_session_expiry(&mut connection, key, session.expires_at).await;
        let payload = redis::cmd("GET")
            .arg(key)
            .query_async::<String>(&mut connection)
            .await
            .expect("read session payload");
        assert!(!payload.contains(session_id));
        let stored: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(stored["subject"], subject);

        assert_eq!(
            repository.delete_session(session_id).await.unwrap(),
            Some(session)
        );
        assert_eq!(repository.load_session(session_id).await.unwrap(), None);
    }
}

#[tokio::test]
async fn login_rate_limit_should_enforce_source_and_global_buckets_atomically() {
    let Some((repository, _connection, _namespace)) = auth_repository().await else {
        return;
    };
    let window = Duration::from_secs(60);

    assert_eq!(
        repository
            .consume_login_attempt("203.0.113.10", 2, 3, window)
            .await
            .expect("first source attempt"),
        None
    );
    assert_eq!(
        repository
            .consume_login_attempt("203.0.113.10", 2, 3, window)
            .await
            .expect("second source attempt"),
        None
    );
    assert!(
        repository
            .consume_login_attempt("203.0.113.10", 2, 3, window)
            .await
            .expect("source rejection")
            .is_some()
    );
    assert!(
        repository
            .consume_login_attempt("203.0.113.11", 2, 3, window)
            .await
            .expect("global rejection")
            .is_some()
    );
}

#[tokio::test]
async fn login_rate_limit_rejects_empty_limits_and_windows() {
    let Some((repository, _, _)) = auth_repository().await else {
        return;
    };
    let window = Duration::from_secs(60);
    for (source, global, duration) in [(0, 1, window), (1, 0, window), (1, 1, Duration::ZERO)] {
        assert!(matches!(
            repository
                .consume_login_attempt("203.0.113.10", source, global, duration)
                .await,
            Err(StoreError::InvalidData { .. })
        ));
    }
}

#[tokio::test]
async fn fixed_sessions_reject_current_and_past_expiry() {
    let Some((repository, _, _)) = auth_repository().await else {
        return;
    };
    let now = Utc::now();
    for (subject, expires_at) in [
        (
            SessionSubjectRecord::Key {
                client_key_id: "key-42".to_owned(),
            },
            now,
        ),
        (
            SessionSubjectRecord::Admin {
                credential_fingerprint: "test-password-fingerprint".to_owned(),
                admin_user_id: "admin".to_owned(),
            },
            now - chrono::Duration::seconds(1),
        ),
    ] {
        let session = AuthSessionRecord {
            subject,
            renewal: None,
            absolute_expires_at: None,
            expires_at,
        };
        assert!(matches!(
            repository.store_session("expired-session", &session).await,
            Err(StoreError::InvalidData { .. })
        ));
    }
}

async fn auth_repository() -> Option<(RedisAuthStateRepository, ConnectionManager, String)> {
    let redis_url = crate::support::test_env("CPR_TEST_REDIS_URL")?;
    let client = redis::Client::open(redis_url).expect("valid CPR_TEST_REDIS_URL");
    let connection = client
        .get_connection_manager()
        .await
        .expect("connect test Redis");
    let namespace = format!("gateway-store-test-{}", Uuid::new_v4());
    let repository = RedisAuthStateRepository::new(connection.clone(), &namespace)
        .expect("valid client state namespace");
    let full_namespace = format!("{namespace}:auth:v1");
    Some((repository, connection, full_namespace))
}

async fn assert_session_expiry(
    connection: &mut ConnectionManager,
    key: &str,
    expires_at: chrono::DateTime<Utc>,
) {
    // PXAT 固定绝对到期时间；PTTL 使用 Redis 时钟，不能与客户端相对时长直接比较
    let (stored_expiry, ttl): (i64, i64) = redis::pipe()
        .cmd("PEXPIRETIME")
        .arg(key)
        .cmd("PTTL")
        .arg(key)
        .query_async(connection)
        .await
        .expect("read session expiry and ttl");
    assert_eq!(stored_expiry, expires_at.timestamp_millis());
    assert!(
        ttl > 0,
        "session must have a finite positive TTL, got {ttl}"
    );
}

#[tokio::test]
async fn unified_session_rejects_invalid_identities_and_loads_legacy_admin_payloads() {
    let Some((repository, mut connection, namespace)) = auth_repository().await else {
        return;
    };
    let token = "malformed-session-fixture";
    let session = AuthSessionRecord {
        subject: SessionSubjectRecord::Key {
            client_key_id: "key-42".to_owned(),
        },
        renewal: None,
        absolute_expires_at: None,
        expires_at: Utc::now() + chrono::Duration::seconds(60),
    };
    repository.store_session(token, &session).await.unwrap();
    assert_eq!(repository.load_session(token).await.unwrap(), Some(session));
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{namespace}:session:*"))
        .query_async(&mut connection)
        .await
        .unwrap();
    assert_eq!(keys.len(), 1);
    let stored: String = redis::cmd("GET")
        .arg(&keys[0])
        .query_async(&mut connection)
        .await
        .unwrap();
    let mut payload: serde_json::Value = serde_json::from_str(&stored).unwrap();
    let mut unknown = payload["subject"].clone();
    unknown["unknown"] = json!(true);
    for subject in [
        unknown,
        json!({"type": "superadmin", "admin_user_id": "admin"}),
        json!({"type": "admin", "admin_user_id": "admin", "credential_fingerprint": "test-password-fingerprint", "client_key_id": "key-42"}),
        json!({"type": "key", "client_key_id": ""}),
        json!({"type": "key", "client_key_id": "key-42", "admin_user_id": "admin"}),
        json!({"type": "key"}),
    ] {
        payload["subject"] = subject;
        redis::cmd("SET")
            .arg(&keys[0])
            .arg(payload.to_string())
            .arg("EX")
            .arg(60)
            .query_async::<()>(&mut connection)
            .await
            .unwrap();
        assert!(
            matches!(
                repository.load_session(token).await,
                Err(StoreError::InvalidData { .. })
            ),
            "{}",
            payload["subject"]
        );
    }

    // 缺少指纹时由认证服务判定会话失效，存储层仍须读出身份
    payload["subject"] = json!({"type": "admin", "admin_user_id": "admin"});
    redis::cmd("SET")
        .arg(&keys[0])
        .arg(payload.to_string())
        .arg("EX")
        .arg(60)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    assert_eq!(
        repository
            .load_session(token)
            .await
            .unwrap()
            .unwrap()
            .subject,
        SessionSubjectRecord::Admin {
            admin_user_id: "admin".to_owned(),
            credential_fingerprint: String::new(),
        }
    );
}

fn renewable_record() -> AuthSessionRecord {
    AuthSessionRecord {
        subject: SessionSubjectRecord::Admin {
            admin_user_id: "admin".into(),
            credential_fingerprint: "fingerprint".into(),
        },
        expires_at: Utc::now() - chrono::Duration::minutes(1),
        absolute_expires_at: Some(Utc::now() + chrono::Duration::minutes(10)),
        renewal: Some(gateway_admin::model::auth::SessionRenewal {
            expires_at: Utc::now() + chrono::Duration::minutes(5),
            access_digest: [1; 32],
            refresh_digest: [2; 32],
            previous: None,
        }),
    }
}

#[tokio::test]
async fn rotation_is_atomic_and_logout_cannot_be_undone_by_inflight_refresh() {
    let Some((repository, _, _)) = auth_repository().await else {
        return;
    };
    let original = renewable_record();
    repository
        .store_session("rotation", &original)
        .await
        .unwrap();
    let mut replacement = original.clone();
    replacement.expires_at = Utc::now() + chrono::Duration::minutes(1);
    replacement.renewal.as_mut().unwrap().refresh_digest = [3; 32];
    let mut competing = replacement.clone();
    competing.renewal.as_mut().unwrap().refresh_digest = [4; 32];
    let (first, second) = tokio::join!(
        repository.compare_exchange_session("rotation", &original, Some(&replacement)),
        repository.compare_exchange_session("rotation", &original, Some(&competing)),
    );
    let first = first.unwrap().unwrap();
    assert_eq!(second.unwrap(), Some(first.clone()));
    assert_eq!(
        repository.load_session("rotation").await.unwrap(),
        Some(first.clone())
    );
    // 过时快照不能撤销已轮换的状态；领域层重新核对后才决定是否撤销
    assert_eq!(
        repository
            .compare_exchange_session("rotation", &original, None)
            .await
            .unwrap(),
        Some(first.clone())
    );
    assert!(
        repository
            .compare_exchange_session("rotation", &first, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repository
            .compare_exchange_session("rotation", &first, Some(&replacement))
            .await
            .unwrap()
            .is_none()
    );
    assert!(repository.load_session("rotation").await.unwrap().is_none());
}

#[tokio::test]
async fn redis_retains_refresh_after_access_expiry_but_never_resurrects_expired_sessions() {
    let Some((repository, mut connection, namespace)) = auth_repository().await else {
        return;
    };
    let original = renewable_record();
    repository
        .store_session("expiry-race", &original)
        .await
        .unwrap();
    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{namespace}:session:*"))
        .query_async(&mut connection)
        .await
        .unwrap();
    assert_session_expiry(
        &mut connection,
        &keys[0],
        original.renewal.as_ref().unwrap().expires_at,
    )
    .await;
    assert_eq!(
        repository.load_session("expiry-race").await.unwrap(),
        Some(original.clone())
    );
    let mut replacement = original.clone();
    replacement.renewal.as_mut().unwrap().expires_at = Utc::now() + chrono::Duration::minutes(6);
    assert_eq!(
        repository
            .compare_exchange_session("expiry-race", &original, Some(&replacement))
            .await
            .unwrap(),
        Some(replacement.clone())
    );
    assert_session_expiry(
        &mut connection,
        &keys[0],
        replacement.renewal.as_ref().unwrap().expires_at,
    )
    .await;
    redis::cmd("PEXPIRE")
        .arg(&keys[0])
        .arg(1)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        repository
            .compare_exchange_session("expiry-race", &replacement, Some(&replacement))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repository
            .load_session("expiry-race")
            .await
            .unwrap()
            .is_none()
    );
}
