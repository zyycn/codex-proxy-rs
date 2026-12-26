//! 注入续期结果验证终态原因、恢复重试及显式截止，不连接外部 Redis

#[path = "../src/lease_renewal.rs"]
mod implementation;

use gateway_core::lifecycle::{
    CancellationReason, CancellationToken, Deadline, LeaseFailure, REQUEST_LEASE_TTL,
    RequestLeaseKind,
};
use implementation::LeaseRenewal;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

fn temporary_error() -> gateway_store::StoreError {
    gateway_store::StoreError::Unavailable {
        backend: gateway_store::StoreBackend::Redis,
        message: "injected renewal failure".into(),
        source: None,
    }
}

#[tokio::test(start_paused = true)]
async fn missing_lease_and_pending_renewal_preserve_distinct_causes() {
    for kind in [
        RequestLeaseKind::ClientAdmission,
        RequestLeaseKind::Credential,
    ] {
        for pending in [false, true] {
            let token = CancellationToken::new();
            let calls = Arc::new(AtomicUsize::new(0));
            let observed = calls.clone();
            let _guard = LeaseRenewal::spawn(
                Deadline::default(),
                None,
                Some((token.clone(), kind)),
                move |_| {
                    observed.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move {
                        if pending {
                            std::future::pending().await
                        } else {
                            Ok(false)
                        }
                    })
                },
            );
            token.cancelled().await;
            token.cancel();
            assert_eq!(
                token.reason(),
                Some(CancellationReason::Lease {
                    kind,
                    failure: if pending {
                        LeaseFailure::RenewalTimedOut
                    } else {
                        LeaseFailure::Lost
                    },
                })
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn temporary_failure_recovers_without_terminal_cancellation() {
    let token = CancellationToken::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let guard = LeaseRenewal::spawn(
        Deadline::default(),
        None,
        Some((token.clone(), RequestLeaseKind::Credential)),
        move |_| {
            let first = observed.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                if first {
                    Err(temporary_error())
                } else {
                    Ok(true)
                }
            })
        },
    );
    tokio::task::yield_now().await;
    for _ in 0..4 {
        tokio::time::advance(REQUEST_LEASE_TTL / 3).await;
        tokio::task::yield_now().await;
    }
    assert!(calls.load(Ordering::SeqCst) >= 4);
    assert_eq!(token.reason(), None);
    drop(guard);
}

#[tokio::test(start_paused = true)]
async fn exhausted_retry_window_retains_expiration_cause() {
    let token = CancellationToken::new();
    let _guard = LeaseRenewal::spawn(
        Deadline::default(),
        None,
        Some((token.clone(), RequestLeaseKind::ClientAdmission)),
        |_| Box::pin(async { Err(temporary_error()) }),
    );
    token.cancelled().await;
    assert_eq!(
        token.reason(),
        Some(CancellationReason::Lease {
            kind: RequestLeaseKind::ClientAdmission,
            failure: LeaseFailure::Expired,
        })
    );
}

#[tokio::test]
async fn explicit_deadline_and_observation_lease_do_not_cancel_business() {
    let token = CancellationToken::new();
    let _guard = LeaseRenewal::spawn(
        std::time::SystemTime::UNIX_EPOCH.into(),
        None,
        Some((token.clone(), RequestLeaseKind::Credential)),
        |_| panic!("elapsed request does not renew"),
    );
    let _observation = LeaseRenewal::spawn(Deadline::default(), None, None, |_| {
        Box::pin(async { Ok(false) })
    });
    tokio::task::yield_now().await;
    assert_eq!(token.reason(), None);
}

#[tokio::test(start_paused = true)]
async fn short_lease_expires_before_a_retry_or_a_late_first_check() {
    let ttl = Duration::from_millis(300);
    for late in [false, true] {
        let token = CancellationToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let started = tokio::time::Instant::now();
        let _guard = LeaseRenewal::spawn(
            Deadline::default(),
            Some(ttl),
            Some((token.clone(), RequestLeaseKind::Credential)),
            move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err(temporary_error()) })
            },
        );
        tokio::task::yield_now().await;
        if late {
            tokio::time::advance(ttl).await;
        }
        token.cancelled().await;
        assert!((ttl..=ttl + Duration::from_millis(2)).contains(&started.elapsed()));
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(!late));
        assert_eq!(
            token.reason(),
            Some(CancellationReason::Lease {
                kind: RequestLeaseKind::Credential,
                failure: LeaseFailure::Expired,
            })
        );
    }
}

#[tokio::test(start_paused = true)]
async fn initial_lease_defers_the_first_renewal_and_drop_stops_the_timer() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let guard = LeaseRenewal::spawn(
        Deadline::default(),
        Some(REQUEST_LEASE_TTL),
        None,
        move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(true) })
        },
    );
    tokio::task::yield_now().await;
    tokio::time::advance(REQUEST_LEASE_TTL / 6).await;
    tokio::task::yield_now().await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    for expected in 1..=2 {
        tokio::time::advance(REQUEST_LEASE_TTL / 3).await;
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), expected);
    }
    drop(guard);
    tokio::time::advance(REQUEST_LEASE_TTL).await;
    tokio::task::yield_now().await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn first_check_uses_the_remaining_lease_without_exceeding_the_normal_interval() {
    for (initial, first_check) in [
        (REQUEST_LEASE_TTL / 2, REQUEST_LEASE_TTL / 6),
        (REQUEST_LEASE_TTL * 2, REQUEST_LEASE_TTL / 3),
    ] {
        let token = CancellationToken::new();
        let _guard = LeaseRenewal::spawn(
            Deadline::default(),
            Some(initial),
            Some((token.clone(), RequestLeaseKind::Credential)),
            |_| Box::pin(async { Ok(false) }),
        );
        assert!(
            tokio::time::timeout(first_check - Duration::from_secs(1), token.cancelled())
                .await
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(2), token.cancelled())
            .await
            .expect("lease loss must be detected at the first scheduled check");
        assert_eq!(
            token.reason(),
            Some(CancellationReason::Lease {
                kind: RequestLeaseKind::Credential,
                failure: LeaseFailure::Lost,
            })
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_short_request_only_needs_a_timer_when_its_lease_could_expire_first() {
    let deadline = (std::time::SystemTime::now() + REQUEST_LEASE_TTL / 6).into();
    let token = CancellationToken::new();
    let covered = LeaseRenewal::spawn(
        deadline,
        Some(REQUEST_LEASE_TTL / 6),
        Some((token.clone(), RequestLeaseKind::ClientAdmission)),
        |_| panic!("the grant already covers the request"),
    );
    assert!(covered.is_none());
    let _guard = LeaseRenewal::spawn(
        deadline,
        Some(REQUEST_LEASE_TTL / 12),
        Some((token.clone(), RequestLeaseKind::ClientAdmission)),
        |_| Box::pin(async { Ok(false) }),
    );
    tokio::time::timeout(REQUEST_LEASE_TTL / 12, token.cancelled())
        .await
        .expect("a shorter lease must be checked before it expires");
}
