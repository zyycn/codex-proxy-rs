//! 检查 API 层依赖与管理路由约定，模块布局和测试镜像由 workspace 架构检查覆盖

use std::{fs, path::Path};

#[test]
fn manifest_should_depend_only_on_core_protocol_and_http_adapter_layers() {
    let manifest = include_str!("../Cargo.toml");
    let forbidden = [
        "codex-proxy-rs",
        "gateway-store",
        "provider-",
        "redis",
        "reqwest",
        "sqlx",
    ];

    assert!(
        forbidden
            .iter()
            .all(|dependency| !manifest.contains(dependency)),
        "gateway-api manifest contains an infrastructure/provider dependency"
    );
}

#[test]
fn admin_routes_should_use_only_get_post_and_static_paths() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/admin");
    let mut combined = String::new();
    for path in all_files(&root) {
        if path.extension().and_then(|value| value.to_str()) == Some("rs") {
            combined.push_str(&fs::read_to_string(path).expect("read admin source"));
        }
    }

    assert!(
        !combined.contains("routing::put")
            && !combined.contains("routing::patch")
            && !combined.contains("routing::delete")
            && !combined.contains("/:id")
            && !combined.contains("/{id}")
    );
}

fn all_files(root: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        for entry in fs::read_dir(path).expect("read architecture directory") {
            let path = entry.expect("read architecture entry").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

#[cfg(feature = "openapi")]
#[tokio::test]
async fn openapi_should_cover_the_control_router_in_both_directions() {
    use std::collections::BTreeSet;

    use axum::{
        body::Body,
        extract::Request,
        http::{StatusCode, header},
    };
    use regex::Regex;
    use tower::ServiceExt as _;

    use crate::support::openapi::{API, is_control_path};

    // Axum 不公开路由表。源码字面量仅提供候选路径，是否注册和支持哪些方法由真实路由判定。
    assert_eq!(API["openapi"], "3.2.1");
    let paths = API["paths"].as_object().expect("OpenAPI paths");
    let mut candidates = paths.keys().cloned().collect::<BTreeSet<_>>();
    let literal = Regex::new(r#""(/[^"?#\s]+)""#).unwrap();
    for file in all_files(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src")) {
        if file.extension().is_some_and(|ext| ext == "rs") {
            let source = fs::read_to_string(file).expect("读取控制面路径");
            for route in literal.captures_iter(&source) {
                if is_control_path(&route[1]) || route[1].starts_with("/plugins/") {
                    candidates.insert(route[1].replace("{*", "{"));
                }
            }
        }
    }

    let fixture = crate::admin::AdminTestFixture::new().await;
    // 使用未注册的方法探测真实组合路由，避免执行任何管理操作。
    let app =
        crate::data_plane::api_bundle(fixture.services, crate::data_plane::api_config()).router();
    let param = Regex::new(r"\{[^}]+\}").unwrap();
    let mut differences = Vec::new();
    for path in candidates {
        let probe = Request::builder()
            .method("PROBE")
            .uri(param.replace_all(&path, "probe").as_ref())
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(probe).await.unwrap();
        let mut actual = BTreeSet::new();
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            let allow = &response.headers()[header::ALLOW];
            actual.extend(
                allow
                    .to_str()
                    .unwrap()
                    .split(',')
                    .map(|m| m.trim().to_ascii_lowercase()),
            );
            // Axum 自动为 GET 实现 HEAD
            if actual.contains("get") {
                actual.remove("head");
            }
        } else if path.ends_with("/api/{path}") && response.status() == StatusCode::UNAUTHORIZED {
            // 插件管理透明转发通过 any 接入，运行时只接受以下六个方法
            actual.extend(["get", "head", "post", "put", "patch", "delete"].map(String::from));
        } else {
            differences.push(format!(
                "{path} 未匹配对应的 Axum 路由，返回 {}",
                response.status()
            ));
            continue;
        }
        let declared = paths
            .get(&path)
            .and_then(|item| item.as_object())
            .into_iter()
            .flat_map(|item| item.keys())
            .filter(|key| {
                matches!(
                    key.as_str(),
                    "get" | "post" | "put" | "patch" | "delete" | "head" | "options" | "trace"
                )
            })
            .cloned()
            .collect::<BTreeSet<_>>();
        if actual != declared {
            differences.push(format!("{path} Axum {actual:?} OpenAPI {declared:?}"));
        }
    }
    assert!(
        differences.is_empty(),
        "控制面路由与契约不一致\n{}",
        differences.join("\n")
    );
}
