//! 复用 HTTP 连接时按本次账号和最新权限决定是否发送

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use gateway_core::{
    account::{AccountOutboundPolicy, ProviderAccountId},
    error::ProviderErrorKind,
    upstream::UpstreamSendState,
};
use gateway_egress::AccountEgress;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

#[tokio::test]
async fn shared_connection_rechecks_each_account_on_first_poll() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(stream);
        for path in ["first", "other", "resumed"] {
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(line, format!("GET /{path} HTTP/1.1\r\n"));
            loop {
                line.clear();
                assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        }
    });
    let blocked = Arc::new(AtomicBool::new(false));
    let current = blocked.clone();
    let policy = AccountOutboundPolicy::new(move |id| {
        id.as_str() != "acct_first" || !current.load(Ordering::Acquire)
    });
    let first = AccountEgress::bind(
        policy.clone(),
        &ProviderAccountId::new("acct_first").unwrap(),
    );
    let other = AccountEgress::bind(policy, &ProviderAccountId::new("acct_other").unwrap());
    let client = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let send = |path: &str| client.get(format!("{base}/{path}")).send();
    let read = async |egress: &AccountEgress, path: &str| {
        let response = egress.execute(send(path)).await.unwrap().unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
    };
    read(&first, "first").await;
    let delayed = first.execute(send("blocked"));
    blocked.store(true, Ordering::Release);
    let error = delayed.await.unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    read(&other, "other").await;
    blocked.store(false, Ordering::Release);
    read(&first, "resumed").await;
    server.await.unwrap();
}
