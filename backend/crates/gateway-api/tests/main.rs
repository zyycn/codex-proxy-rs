//! API 层测试入口，以及静态页面资源解析与服务测试

mod admin;
mod architecture;
mod auth;
mod data_plane;
mod diagnostics;
mod health;
mod key_usage;
mod middleware;
mod support;

use std::{fs, io::Read as _, process::Command};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use flate2::read::GzDecoder;
use tower::ServiceExt as _;

const HASHED_ASSETS: [(&str, &[u8], bool); 3] = [
    ("assets/app-abc123.js", &[b';'; 1024], true),
    ("assets/font-abc123.woff2", &[0u8; 1024], false),
    ("assets/small-abc123.js", &[b';'; 1023], false),
];

#[tokio::test]
async fn api_should_serve_resolved_assets_with_relative_environment_override() {
    const CHILD_ENV: &str = "CPR_TEST_ASSET_DIRECTORY";
    let Ok(directory) = std::env::var(CHILD_ENV) else {
        let directory = std::env::temp_dir().join(format!("cpr-assets-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(directory.join("deploy")).expect("config directory");
        let dist = directory.join("web/dist");
        fs::create_dir_all(dist.join("assets")).expect("asset directory");
        fs::write(dist.join("index.html"), "resolved-web-assets").expect("index");
        fs::write(dist.join("favicon.svg"), "<svg/>").expect("favicon");
        for (file, bytes, _) in HASHED_ASSETS {
            fs::write(dist.join(file), bytes).expect("hashed asset");
        }
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "api_should_serve_resolved_assets_with_relative_environment_override",
            ])
            .current_dir(&directory)
            .env(CHILD_ENV, &directory)
            .env("CPR_WEB_DIST_DIR", "../web/dist")
            .output()
            .expect("isolated asset directory test");
        fs::remove_dir_all(directory).expect("remove fixture");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    let mut config = gateway_api::ApiConfig {
        asset_directory: "unused".into(),
        cors_allowed_origins: Vec::new(),
        request_timeout_seconds: None,
        request_id_header: "x-request-id".to_owned(),
    };
    config
        .resolve_and_validate(&std::path::Path::new(&directory).join("deploy"))
        .expect("resolved API config");
    let admin = admin::AdminTestFixture::new().await;
    let router = data_plane::api_router_with_config(admin.services, config);
    for (uri, status, expected_body) in [
        ("/", StatusCode::OK, "resolved-web-assets"),
        ("/favicon.svg", StatusCode::OK, "<svg/>"),
        ("/assets/missing.svg", StatusCode::NOT_FOUND, ""),
        ("/plugins/one/main", StatusCode::OK, "resolved-web-assets"),
    ] {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{uri}");
        assert_eq!(response.headers()["cache-control"], "no-cache", "{uri}");
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), expected_body.as_bytes(), "{uri}");
    }
    assert_hashed_asset_responses(router).await;
}

async fn assert_hashed_asset_responses(router: Router) {
    const IMMUTABLE: &str = "public, max-age=31536000, immutable";
    for (file, expected, gzip) in HASHED_ASSETS {
        let request = || Request::get(format!("/{file}")).header(header::ACCEPT_ENCODING, "gzip");
        let response = router
            .clone()
            .oneshot(request().body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{file}");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            IMMUTABLE,
            "{file}"
        );
        if gzip {
            assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
            let conditional = request().header(
                header::IF_MODIFIED_SINCE,
                &response.headers()[header::LAST_MODIFIED],
            );
            let compressed = to_bytes(response.into_body(), 4096).await.unwrap();
            let mut decoded = Vec::new();
            GzDecoder::new(compressed.as_ref())
                .read_to_end(&mut decoded)
                .unwrap();
            assert_eq!(decoded, expected);

            let unchanged = router
                .clone()
                .oneshot(conditional.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(unchanged.headers()[header::CACHE_CONTROL], IMMUTABLE);
            assert!(!unchanged.headers().contains_key(header::CONTENT_ENCODING));
            assert!(to_bytes(unchanged.into_body(), 0).await.unwrap().is_empty());
        } else {
            assert!(
                !response.headers().contains_key(header::CONTENT_ENCODING),
                "{file}"
            );
            assert_eq!(
                to_bytes(response.into_body(), 4096).await.unwrap().as_ref(),
                expected,
                "{file}"
            );
        }
    }
}
