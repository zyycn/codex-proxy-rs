//! 使用真实插件完成事件驱动绑定，受控端口只推进过期时钟，不预置任务归属

use super::{Call, Fixture, config, finish, payload};
use crate::support::provider::BindingCall::{Bind, Lookup, Release};
use futures::StreamExt as _;
use gateway_core::error::ProviderErrorKind;
use serde_json::json;

#[tokio::test]
async fn expired_binding_stops_routing_and_a_late_release_cannot_erase_its_replacement() {
    let config = config(
        json!([
            {"method":"POST","path":"/tasks","operation":"tasks.create","account":"schedule"},
            {"method":"GET","path":"/tasks/{id}","operation":"tasks.read","account":{"bound":{"parameter":"id"}}},
            {"method":"DELETE","path":"/tasks/{id}","operation":"tasks.delete","account":{"bound":{"parameter":"id"}}}
        ]),
        json!({
            "tasks.create":{"binding":{"kind":"bind","task_id":"job","ttl_seconds":5}},
            "tasks.read":{"body":"ready"},
            "tasks.delete":{"body":"deleting","binding":{"kind":"release"}}
        }),
    );
    let fixture = Fixture::new(config, 1).await;
    fixture.ports.accounts.lock().unwrap()[0].max_concurrency = 2;
    let create = || fixture.start(Call::new("POST", "/tasks"), payload(b""));
    let read = || fixture.start(Call::new("GET", "/tasks/job"), payload(b""));
    let delete = || fixture.start(Call::new("DELETE", "/tasks/job"), payload(b""));
    finish(create().await.unwrap()).await;
    fixture.ports.advance_binding_time(4);
    finish(create().await.unwrap()).await;
    // 先交付一块旧响应，直到相同账号、同一任务再次绑定后才消费旧终态
    let mut late = delete().await.unwrap();
    let event = late.next().await.unwrap().unwrap();
    assert!(event.wire_event().is_some());
    assert_eq!(fixture.ports.binding_calls(), [Bind(5), Bind(5), Lookup]);
    fixture.ports.advance_binding_time(1);
    let Err(error) = read().await else {
        panic!("duplicate creation extended the original lifetime")
    };
    assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    assert_eq!(fixture.ports.binding_count(), 1);
    assert_eq!(fixture.calls().len(), 3);

    finish(create().await.unwrap()).await;
    finish(late).await;
    assert_eq!(fixture.ports.binding_count(), 1);
    finish(read().await.unwrap()).await;
    finish(delete().await.unwrap()).await;
    assert_eq!(fixture.ports.binding_count(), 0);
    let Err(error) = read().await else {
        panic!("released task still resolved")
    };
    assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    assert_eq!(
        fixture.ports.binding_calls(),
        [
            Bind(5),
            Bind(5),
            Lookup,
            Lookup,
            Bind(5),
            Release,
            Lookup,
            Lookup,
            Release,
            Lookup
        ]
    );
    assert_eq!(fixture.calls().len(), 6);
    assert_eq!(fixture.ports.active_leases(), 0);
    fixture.runtime.shutdown().await;
}

#[tokio::test]
async fn invalid_binding_actions_and_trailing_errors_leave_the_current_owner_intact() {
    let bound = json!({"bound":{"parameter":"id"}});
    let fixture = Fixture::new(
        config(
            json!([
                {"method":"POST","path":"/tasks","operation":"tasks.create","account":"schedule"},
                {"method":"POST","path":"/orphan","operation":"tasks.orphan","account":"schedule"},
                {"method":"POST","path":"/anonymous","operation":"tasks.anonymous"},
                {"method":"POST","path":"/copy/{id}","operation":"tasks.copy","account":bound},
                {"method":"POST","path":"/delete/{id}","operation":"tasks.delete","account":bound},
                {"method":"POST","path":"/fault/{id}","operation":"tasks.fault","account":bound},
                {"method":"GET","path":"/tasks/{id}","operation":"tasks.read","account":bound}
            ]),
            json!({
                "tasks.create":{"binding":{"kind":"bind","task_id":"job","ttl_seconds":1}},
                "tasks.orphan":{"binding":{"kind":"release"}},
                "tasks.anonymous":{"binding":{"kind":"bind","task_id":"other","ttl_seconds":3}},
                "tasks.copy":{"binding":{"kind":"bind","task_id":"other","ttl_seconds":2}},
                "tasks.delete":{"binding":{"kind":"release"},"after_complete":true},
                "tasks.fault":{"binding":{"kind":"release"},"tail_error":true},
                "tasks.read":{}
            }),
        ),
        1,
    )
    .await;
    finish(
        fixture
            .start(Call::new("POST", "/tasks"), payload(b""))
            .await
            .unwrap(),
    )
    .await;
    for (path, kind) in [
        ("/orphan", ProviderErrorKind::Protocol),
        ("/anonymous", ProviderErrorKind::Protocol),
        ("/copy/job", ProviderErrorKind::Protocol),
        ("/delete/job", ProviderErrorKind::Protocol),
        ("/fault/job", ProviderErrorKind::Unavailable),
    ] {
        let mut stream = fixture
            .start(Call::new("POST", path), payload(b""))
            .await
            .unwrap();
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.kind(), kind, "{path}");
        assert!(error.retry_is_prohibited());
        drop(stream);
        assert_eq!(fixture.ports.active_leases(), 0);
        assert_eq!(fixture.ports.binding_count(), 1);
    }
    finish(
        fixture
            .start(Call::new("GET", "/tasks/job"), payload(b""))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        fixture.ports.binding_calls(),
        [Bind(1), Lookup, Lookup, Lookup, Lookup]
    );
    assert_eq!(fixture.calls().len(), 7);
    fixture.runtime.shutdown().await;
}
