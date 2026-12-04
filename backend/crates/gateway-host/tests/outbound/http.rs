//! 验证受管 HTTP 的协议、网络约束、时限与正文资源回收

use std::time::Duration;

use gateway_core::{account::OutboundProxy, upstream::UpstreamSendState};
use gateway_host::outbound::{HttpClient, HttpErrorKind, HttpRequest, NetworkPolicy};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

fn request(url: String) -> HttpRequest {
    HttpRequest {
        method: "GET".into(),
        url,
        headers: vec![],
        body: vec![],
        maximum_body_bytes: 0,
    }
}

fn local_network() -> NetworkPolicy {
    NetworkPolicy::new(&["127.0.0.0/8".into(), "::1/128".into()]).unwrap()
}

#[tokio::test]
async fn managed_https_http2_uses_authority_without_an_extra_host_header() {
    use std::sync::Arc;

    use crate::support::network::{FixedDns, Mode, ROOT, Server};

    let mut server = Server::start(Mode::Http2Origin, true, "127.0.0.1:0").await;
    let url = format!("https://upstream.test:{}/query", server.address.port());
    let client = HttpClient::with_root_certificates(vec![ROOT.to_vec()])
        .unwrap()
        .with_resolver(Arc::new(FixedDns(server.address.ip())));
    let mut response = client
        .open(
            request(url.clone()),
            None,
            &local_network(),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body.read(64).await.unwrap().unwrap(), "secured");
    let observation = server.next().await;
    assert!(
        observation
            .head
            .starts_with(&format!("GET {url} HTTP/2.0\r\n"))
    );
    assert_eq!(observation.sni.as_deref(), Some("upstream.test"));
}

#[tokio::test]
async fn managed_http_does_not_follow_redirects_or_fall_back_from_proxy() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", "http://unresolvable.invalid/"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = HttpClient::new().unwrap();
    let response = client
        .open(
            request(server.uri()),
            None,
            &local_network(),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(response.status, 302);
    drop(response);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy =
        OutboundProxy::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    drop(listener);
    let error = client
        .open(
            request(server.uri()),
            Some(&proxy),
            &local_network(),
            Duration::from_secs(2),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.send_state, UpstreamSendState::NotSent);
    assert_eq!(error.kind(), HttpErrorKind::Transport);
}

#[tokio::test]
async fn managed_http_caps_chunks_and_recovers_capacity_after_body_drop() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![42; 300_000]))
        .mount(&server)
        .await;
    let client = HttpClient::new().unwrap();
    let mut response = client
        .open(
            request(server.uri()),
            None,
            &local_network(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let mut size = 0;
    while let Some(chunk) = response.body.read(1003).await.unwrap() {
        assert!(chunk.len() <= 1003);
        assert!(chunk.iter().all(|byte| *byte == 42));
        size += chunk.len();
    }
    assert_eq!(size, 300_000);
    drop(response);
    let mut bodies = Vec::new();
    for _ in 0..128 {
        bodies.push(
            client
                .open(
                    request(server.uri()),
                    None,
                    &local_network(),
                    Duration::from_secs(5),
                )
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        client
            .open(
                request(server.uri()),
                None,
                &local_network(),
                Duration::from_secs(5)
            )
            .await
            .err()
            .unwrap()
            .send_state,
        UpstreamSendState::NotSent
    );
    bodies.pop();
    assert!(
        client
            .open(
                request(server.uri()),
                None,
                &local_network(),
                Duration::from_secs(5)
            )
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn managed_http_body_limit_rejects_all_reads_after_exceeding_capacity() {
    let limit = 32 * 1024 * 1024;
    let server = MockServer::start().await;
    let client = HttpClient::new().unwrap();
    for size in [limit, limit + 1] {
        server.reset().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![42; size]))
            .expect(1)
            .mount(&server)
            .await;
        let mut response = client
            .open(
                request(server.uri()),
                None,
                &local_network(),
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        let mut received = 0;
        let result = loop {
            match response.body.read(64 * 1024).await {
                Ok(Some(chunk)) => received += chunk.len(),
                result => break result,
            }
        };
        if size == limit {
            assert!(result.unwrap().is_none());
            assert_eq!(received, limit);
        } else {
            assert!(received <= limit);
            let error = result.unwrap_err();
            assert_eq!(error.kind(), HttpErrorKind::Response);
            assert_eq!(error.send_state, UpstreamSendState::Sent);
            assert_eq!(error.reason(), "response size");
            assert_eq!(
                response.body.read(1).await.unwrap_err().reason(),
                "response size"
            );
            assert_eq!(
                response
                    .body
                    .read_with_timeout(1, Duration::from_secs(1))
                    .await
                    .unwrap_err()
                    .reason(),
                "response size"
            );
        }
    }
}

#[tokio::test]
async fn managed_http_deadline_and_invalid_headers_preserve_send_facts() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(300)))
        .expect(1)
        .mount(&server)
        .await;
    let client = HttpClient::new().unwrap();
    let mut invalid = request(server.uri());
    invalid
        .headers
        .push(("proxy-authorization".into(), b"secret-test-only".to_vec()));
    let error = client
        .open(invalid, None, &local_network(), Duration::from_secs(2))
        .await
        .err()
        .unwrap();
    assert_eq!(error.send_state, UpstreamSendState::NotSent);
    assert_eq!(error.kind(), HttpErrorKind::InvalidRequest);
    assert!(!format!("{error:?}").contains("secret-test-only"));
    let error = client
        .open(
            request(server.uri()),
            None,
            &local_network(),
            Duration::from_millis(100),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.send_state, UpstreamSendState::Ambiguous);
    assert_eq!(error.kind(), HttpErrorKind::Timeout);
}

#[tokio::test]
async fn buffered_body_cannot_extend_the_request_deadline() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![42; 1024]))
        .expect(1)
        .mount(&server)
        .await;
    let client = HttpClient::new().unwrap();
    let mut response = client
        .open(
            request(server.uri()),
            None,
            &local_network(),
            Duration::from_millis(300),
        )
        .await
        .unwrap();
    assert_eq!(
        response.body.read(1).await.unwrap().unwrap().as_ref(),
        &[42]
    );
    // 上游已返回整块数据，插件延迟读取也不能绕过调用期限
    tokio::time::sleep(Duration::from_millis(320)).await;
    let error = response.body.read(1).await.unwrap_err();
    assert_eq!(error.send_state, UpstreamSendState::Sent);
    assert_eq!(error.kind(), HttpErrorKind::Timeout);
}

#[tokio::test]
async fn resource_body_reads_outlive_opening_but_keep_a_per_read_timeout() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (send_next, next) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut buffer = [0; 1024];
        while !head.ends_with(b"\r\n\r\n") {
            let count = socket.read(&mut buffer).await.unwrap();
            assert!(count > 0 && head.len() < 16 * 1024);
            head.extend_from_slice(&buffer[..count]);
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\na")
            .await
            .unwrap();
        next.await.unwrap();
        socket.write_all(b"b").await.unwrap();
        assert_eq!(socket.read(&mut buffer).await.unwrap(), 0);
    });
    let mut response = HttpClient::new()
        .unwrap()
        .open(request(url), None, &local_network(), Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(response.body.read(1).await.unwrap().unwrap(), "a");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    send_next.send(()).unwrap();
    assert_eq!(
        response
            .body
            .read_with_timeout(1, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap(),
        "b"
    );
    let error = response
        .body
        .read_with_timeout(1, Duration::from_millis(100))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), HttpErrorKind::Timeout);
    assert_eq!(error.send_state, UpstreamSendState::Sent);
    drop(response);
    tokio::time::timeout(Duration::from_secs(1), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cancelling_dns_releases_the_request_slot_without_starting_http() {
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use gateway_host::outbound::DnsResolver;

    struct PendingDns;
    impl DnsResolver for PendingDns {
        fn resolve(
            &self,
            _: String,
            _: u16,
        ) -> BoxFuture<'static, std::io::Result<Vec<std::net::SocketAddr>>> {
            Box::pin(std::future::pending())
        }
    }

    let client = HttpClient::new()
        .unwrap()
        .with_resolver(Arc::new(PendingDns));
    // 超过总并发容量，逐次取消仍不能积累占用
    for _ in 0..129 {
        assert!(
            tokio::time::timeout(
                Duration::from_millis(1),
                client.open(
                    request("https://pending.invalid/".into()),
                    None,
                    &NetworkPolicy::default(),
                    Duration::from_secs(1),
                ),
            )
            .await
            .is_err()
        );
    }
}

#[tokio::test]
async fn managed_http_enforces_the_callers_body_limit_before_sending() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(2)
        .mount(&server)
        .await;
    let client = HttpClient::new().unwrap();
    let maximum = 17 * 1024 * 1024;
    for (size, limit, accepted) in [
        (maximum, maximum, true),
        (maximum + 1, maximum, false),
        (maximum + 1, maximum + 1, true),
    ] {
        let mut request = request(server.uri());
        request.method = "POST".into();
        request.body = vec![b'x'; size];
        request.maximum_body_bytes = limit;
        let result = client
            .open(request, None, &local_network(), Duration::from_secs(10))
            .await;
        if accepted {
            assert_eq!(result.unwrap().status, 200);
        } else {
            let error = result.err().unwrap();
            assert_eq!(error.kind(), HttpErrorKind::InvalidRequest);
            assert_eq!(error.send_state, UpstreamSendState::NotSent);
        }
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body.len(), maximum);
    assert_eq!(requests[1].body.len(), maximum + 1);
}

#[tokio::test]
async fn deployment_proxy_routes_managed_http_and_account_probes() {
    use gateway_admin::ports::proxy::{ProbeRoute, ProxyProbe};
    use gateway_host::proxy_probe::HttpProxyProbe;

    if let Ok(origin) = std::env::var("CPR_TEST_EGRESS_ORIGIN") {
        let selected =
            OutboundProxy::parse(&std::env::var("CPR_TEST_EGRESS_SELECTED").unwrap()).unwrap();
        let outside = origin.replace("127.0.0.1", "localhost");
        let managed = HttpClient::new().unwrap();
        let http = |url: String, proxy| {
            let managed = &managed;
            async move {
                managed
                    .open(
                        request(url),
                        proxy,
                        &local_network(),
                        Duration::from_secs(2),
                    )
                    .await
                    .unwrap()
                    .status
            }
        };
        let probe = HttpProxyProbe::new(&outside);
        let observed = |result: gateway_admin::model::proxies::ProxyTestResult| {
            result.exit_ipv4.unwrap().octets()[3]
        };
        assert_eq!(observed(probe.test(ProbeRoute::Direct, false).await), 1);
        assert_eq!(http(origin.clone(), Some(&selected)).await, 203);
        assert_eq!(http(origin, None).await, 200);
        let expect_env = std::env::var_os("HTTP_PROXY").is_some();
        assert_eq!(
            http(outside, None).await,
            if expect_env { 202 } else { 200 }
        );
        assert_eq!(
            observed(probe.test(ProbeRoute::Deployment, false).await),
            if expect_env { 2 } else { 1 }
        );
        println!("checked managed egress");
        return;
    }

    let origin = MockServer::start().await;
    let env = MockServer::start().await;
    let selected = MockServer::start().await;
    for (server, code, ip) in [
        (&origin, 200, "192.0.2.1"),
        (&env, 202, "192.0.2.2"),
        (&selected, 203, "192.0.2.3"),
    ] {
        Mock::given(any())
            .respond_with(ResponseTemplate::new(code).set_body_json(serde_json::json!({"ip": ip})))
            .mount(server)
            .await;
    }
    for configured in [true, false] {
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "REQUEST_METHOD",
        ] {
            command
                .env_remove(name)
                .env_remove(name.to_ascii_lowercase());
        }
        if configured {
            command
                .env("HTTP_PROXY", env.uri())
                .env("NO_PROXY", "127.0.0.0/8");
        }
        let output = command
            .args([
                "--exact",
                "outbound::http::deployment_proxy_routes_managed_http_and_account_probes",
                "--nocapture",
            ])
            .env("CPR_TEST_EGRESS_ORIGIN", origin.uri())
            .env("CPR_TEST_EGRESS_SELECTED", selected.uri())
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("checked managed egress"));
    }
}
