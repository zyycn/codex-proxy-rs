//! 验证准入恢复读取精确时间窗口与运行中请求事实

use chrono::{DateTime, Duration, Utc};
use gateway_store::postgres::{
    ClientAdmissionRecentRequest, ClientAdmissionRecovery, ClientAdmissionRecoveryRepository,
    ClientAdmissionRunningRequest, PgClientAdmissionRecoveryRepository,
};
use sqlx::PgPool;

use super::TestDatabase;

#[tokio::test]
async fn recovery_loads_precise_window_and_running_request_facts() {
    let Some(database) = TestDatabase::create("admission_recovery").await else {
        return;
    };
    let now = DateTime::from_timestamp_micros(Utc::now().timestamp_micros())
        .expect("current time is representable at PostgreSQL precision");
    let window_started_at = now - Duration::seconds(60);
    seed_request(
        &database.pool,
        "old-running",
        now - Duration::seconds(120),
        now + Duration::seconds(30),
        "running",
    )
    .await;
    seed_request(
        &database.pool,
        "old-complete",
        now - Duration::seconds(90),
        now - Duration::seconds(30),
        "succeeded",
    )
    .await;
    seed_request(
        &database.pool,
        "recent-complete",
        now - Duration::seconds(20),
        now + Duration::seconds(10),
        "succeeded",
    )
    .await;
    seed_request(
        &database.pool,
        "recent-running",
        now - Duration::seconds(10),
        now + Duration::seconds(40),
        "running",
    )
    .await;
    seed_request(
        &database.pool,
        "old-missing-lease",
        now - Duration::seconds(121),
        now + Duration::seconds(50),
        "running",
    )
    .await;
    sqlx::query("delete from model_request_leases where request_id = 'old-missing-lease'")
        .execute(&database.pool)
        .await
        .expect("remove missing lease fixture");

    seed_request(
        &database.pool,
        "nested-child",
        now - Duration::seconds(8),
        now + Duration::seconds(30),
        "running",
    )
    .await;
    sqlx::query(
        "update model_requests set client_transport = 'internal_plugin',
           request_kind = case id when 'recent-running' then 'plugin_bound_model' else 'plugin_child_model' end
         where id in ('nested-child', 'recent-running')",
    )
    .execute(&database.pool)
    .await
    .unwrap();

    let repository = PgClientAdmissionRecoveryRepository::new(database.pool.clone());
    let actual = repository
        .load_client_admission_recovery(window_started_at)
        .await
        .expect("load precise admission recovery facts");
    let expected = vec![ClientAdmissionRecovery {
        client_api_key_ref: "key-recovery".to_owned(),
        recent_requests: vec![
            ClientAdmissionRecentRequest {
                model_request_id: "recent-complete".to_owned(),
                started_at: now - Duration::seconds(20),
            },
            ClientAdmissionRecentRequest {
                model_request_id: "recent-running".to_owned(),
                started_at: now - Duration::seconds(10),
            },
        ],
        running_requests: vec![
            ClientAdmissionRunningRequest {
                model_request_id: "old-running".to_owned(),
                lease_expires_at: now + Duration::seconds(30),
            },
            ClientAdmissionRunningRequest {
                model_request_id: "recent-running".to_owned(),
                lease_expires_at: now + Duration::seconds(40),
            },
        ],
    }];
    assert_eq!(actual, expected);

    database.close().await;
}

#[tokio::test]
async fn settlement_excludes_stale_occupancy_but_keeps_rpm_and_requires_the_same_key() {
    let Some(database) = TestDatabase::create("settled_admission").await else {
        return;
    };
    let now = Utc::now();
    for (id, key, amount) in [
        ("settled", "key-recovery", 1),
        ("zero", "key-recovery", 0),
        ("other", "different-key", 1),
    ] {
        seed_request(
            &database.pool,
            id,
            now - Duration::seconds(10),
            now + Duration::seconds(30),
            "running",
        )
        .await;
        sqlx::query(
            "insert into client_api_key_charge_events
                (request_id, client_api_key_id, amount_usd, completed_at)
             values ($1, $2, $3::integer, $4)",
        )
        .bind(id)
        .bind(key)
        .bind(amount)
        .bind(now)
        .execute(&database.pool)
        .await
        .unwrap();
    }
    let rows = PgClientAdmissionRecoveryRepository::new(database.pool.clone())
        .load_client_admission_recovery(now - Duration::seconds(60))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].recent_requests.len(), 3);
    assert_eq!(rows[0].running_requests.len(), 1);
    assert_eq!(rows[0].running_requests[0].model_request_id, "other");
    database.close().await;
}

async fn seed_request(
    pool: &PgPool,
    id: &str,
    started_at: DateTime<Utc>,
    lease_expires_at: DateTime<Utc>,
    outcome: &str,
) {
    let completed_at = (outcome != "running").then_some(started_at + Duration::seconds(1));
    sqlx::query(
        "insert into model_requests (
           id, client_api_key_ref, operation, client_transport, requested_model_id, outcome, started_at, recovery_lease_expires_at, completed_at, request_observation_json
         ) values (
           $1, 'key-recovery', 'responses', 'http_sse', 'coding', $2, $3, $4, $5,
           jsonb_strip_nulls(jsonb_build_object(
           'request', jsonb_build_object(
             'configRevision', 1,
             'protocol', 'openai',
             'endpoint', '/v1/responses',
             'compact', false),
           'routing', jsonb_build_object(
             'scope', 'all',
             'groupRefs', '{}'::text[],
             'groupNamesSnapshot', '[]'::jsonb)))
         )",
    )
    .bind(id)
    .bind(outcome)
    .bind(started_at)
    .bind((outcome != "running").then_some(lease_expires_at))
    .bind(completed_at)
    .execute(pool)
    .await
    .expect("seed model request recovery fact");
    if outcome == "running" {
        sqlx::query(
            "insert into model_request_leases (request_id, lease_expires_at) values ($1, $2)",
        )
        .bind(id)
        .bind(lease_expires_at)
        .execute(pool)
        .await
        .expect("seed running lease");
    }
}
