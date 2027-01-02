//! 以管理端 OpenAPI 契约校验 Axum 测试中实际收发的请求和响应

use std::{
    collections::HashMap,
    io::Read as _,
    sync::{Arc, LazyLock, Mutex, OnceLock},
};

use axum::{
    Extension, Router,
    body::{Body, HttpBody as _, to_bytes},
    extract::{Path, Request},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::Response,
    routing::any,
};
use http_body_util::BodyExt as _;
use jsonschema::{OpenApi, Registry, Validator};
use serde_json::Value;
use tower::ServiceExt as _;

pub(crate) static API: LazyLock<Value> = LazyLock::new(gateway_api::admin_openapi);

pub(crate) fn is_control_path(route: &str) -> bool {
    // /plugins/ 下还有由 SPA 处理的页面路由
    [
        "/api/admin/",
        "/api/auth/",
        "/api/key-usage/",
        "/plugins/resources/",
        "/plugins/callbacks/",
    ]
    .iter()
    .any(|prefix| {
        route
            .strip_prefix(prefix)
            .is_some_and(|tail| tail != "{*path}")
    })
}

type Params = HashMap<String, String>;

// 完整 API 的入口会先经过改写 URI 的 fallback service，外层没有 MatchedPath。
// 静态路径直接查表，动态参数交给 Axum 按契约中的模板解码。
async fn lookup(uri: &str) -> Option<(&'static str, Params)> {
    static DYNAMIC: LazyLock<Router> = LazyLock::new(|| {
        let mut app = Router::new();
        for path in API["paths"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|path| path.contains('{'))
        {
            let route = path.replace("{path}", "{*path}");
            app =
                app.route(
                    &route,
                    any(move |Path(params): Path<Params>| async move {
                        Extension((path.as_str(), params))
                    }),
                );
        }
        app
    });
    if let Some((path, _)) = API["paths"].as_object().unwrap().get_key_value(uri) {
        return Some((path, Params::new()));
    }
    let probe = Request::builder().uri(uri).body(Body::empty()).unwrap();
    DYNAMIC
        .clone()
        .oneshot(probe)
        .await
        .unwrap()
        .extensions_mut()
        .remove()
}

const DOCUMENT: &str = "https://gateway.invalid/openapi.json";

struct Schema {
    pointer: String,
    validator: OnceLock<Validator>,
}

// 同一份文档只解析一次本地引用，相同的参数和正文 Schema 共用延迟编译结果
fn validator(schema: &Value) -> &'static Validator {
    static REGISTRY: LazyLock<Registry<'static>> = LazyLock::new(|| {
        Registry::new()
            .add(DOCUMENT, OpenApi::document(&*API))
            .unwrap()
            .prepare()
            .expect("解析 OpenAPI 引用")
    });
    static SCHEMAS: LazyLock<HashMap<&Value, Schema>> = LazyLock::new(|| {
        let mut schemas = HashMap::new();
        index_schemas(&API, "", &mut schemas);
        schemas
    });
    let item = SCHEMAS.get(schema).expect("未声明 Schema");
    item.validator.get_or_init(|| {
        jsonschema::options()
            .with_registry(&REGISTRY)
            .offline()
            .build_at(DOCUMENT, &item.pointer)
            .expect("编译管理端 JSON Schema")
    })
}

fn index_schemas<'a>(value: &'a Value, pointer: &str, index: &mut HashMap<&'a Value, Schema>) {
    match value {
        Value::Object(obj) => {
            for (name, child) in obj {
                let key = name.replace('~', "~0").replace('/', "~1");
                let path = format!("{pointer}/{key}");
                if name != "schema" && path != "/components/schemas" {
                    index_schemas(child, &path, index);
                }
                if matches!(name.as_str(), "schema" | "itemSchema" | "contentSchema") {
                    index.entry(child).or_insert_with(|| Schema {
                        pointer: path,
                        validator: OnceLock::new(),
                    });
                }
            }
        }
        Value::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                index_schemas(child, &format!("{pointer}/{i}"), index);
            }
        }
        _ => {}
    }
}

fn resolve(spec: &Value) -> &Value {
    match spec["$ref"].as_str() {
        Some(reference) => API
            .pointer(reference.strip_prefix('#').expect("本地引用"))
            .expect("OpenAPI 定义"),
        None => spec,
    }
}

pub(crate) fn assert_invalid_post(path: &str, payload: &Value) {
    let request = &API["paths"][path]["post"]["requestBody"];
    let schema = &request["content"]["application/json"]["schema"];
    assert!(schema.is_object(), "{path} 未声明 JSON 请求体");
    assert!(
        !validator(schema).is_valid(payload),
        "{path} 契约接受了错误的请求结构"
    );
}

fn validate(operation: &str, schema: &Value, value: &Value) {
    // 只报告契约位置，避免暴露密钥和用户输入
    if let Err(error) = validator(schema).validate(value) {
        panic!("{operation} 不符合契约 {}", error.schema_path());
    }
}

// 校验实际消费到的一条 SSE 消息，避免为了检查契约而读完整个流。
pub(crate) fn assert_json_event(path: &str, event: &Value) {
    let op = &API["paths"][path]["get"];
    let item = &op["responses"]["200"]["content"]["text/event-stream"]["itemSchema"];
    validate(path, item, event);
    let data = serde_json::from_str(event["data"].as_str().expect("SSE data")).expect("JSON 事件");
    validate(path, &item["properties"]["data"]["contentSchema"], &data);
}

fn check_scalar(operation: &str, spec: &Value, raw: Option<&str>, name: &str) {
    let Some(raw) = raw else {
        assert!(spec["required"] != true, "{operation} 缺少参数 {name}");
        return;
    };
    let schema = &spec["schema"];
    let ty = &resolve(schema)["type"];
    let is_number_or_bool =
        |v: &Value| matches!(v.as_str(), Some("integer" | "number" | "boolean"));
    let value = if is_number_or_bool(ty)
        || ty
            .as_array()
            .is_some_and(|types| types.iter().any(is_number_or_bool))
    {
        serde_json::from_str(raw).expect("数字或布尔参数")
    } else {
        Value::String(raw.to_owned())
    };
    validate(operation, schema, &value);
}

fn check_parameters(operation: &str, op: &Value, path: &Params, query: &str, headers: &HeaderMap) {
    let mut pairs = url::form_urlencoded::parse(query.as_bytes()).collect::<Vec<_>>();
    for param in op["parameters"].as_array().into_iter().flatten() {
        let param = resolve(param);
        let name = param["name"].as_str().expect("请求参数名");
        let pair;
        let raw = match param["in"].as_str() {
            Some("path") => path.get(name).map(String::as_str),
            Some("query") => {
                pair = pairs
                    .iter()
                    .position(|(key, _)| key == name)
                    .map(|i| pairs.swap_remove(i).1);
                pair.as_deref()
            }
            Some("header") => headers.get(name).map(|h| h.to_str().expect("请求头")),
            _ => panic!("{operation} 未支持的请求参数 {name}"),
        };
        check_scalar(operation, param, raw, name);
    }
    // 透明转发和插件回调将其余查询参数原样交给插件
    let passthrough = op["responses"]["200"]["content"].get("*/*").is_some()
        && op["responses"]["default"]["content"].get("*/*").is_some();
    assert!(
        pairs.is_empty() || passthrough,
        "{operation} 含未声明的查询参数"
    );
}

fn json_schema<'a>(
    operation: &str,
    spec: &'a Value,
    content_type: Option<&HeaderValue>,
) -> Option<&'a Value> {
    let media = content_type.map_or("application/octet-stream", |value| {
        value
            .to_str()
            .expect("媒体类型")
            .split(';')
            .next()
            .unwrap()
            .trim()
    });
    let content = &spec["content"];
    if let Some(item) = content.get(media) {
        if media == "application/json" || media.ends_with("+json") {
            let schema = &item["schema"];
            assert!(schema.is_object(), "{operation} 未声明 JSON Schema");
            return Some(schema);
        }
    } else {
        let (kind, _) = media.split_once('/').expect("媒体类型");
        assert!(
            content.get(format!("{kind}/*")).is_some() || content.get("*/*").is_some(),
            "{operation} 未声明该媒体类型"
        );
    }
    None
}

async fn check_response(
    operation: &str,
    op: &Value,
    response: Response,
    head: bool,
) -> (Response, Value) {
    let status = response.status();
    let responses = &op["responses"];
    let spec = resolve(
        responses
            .get(status.as_str())
            .unwrap_or(&responses["default"]),
    );
    assert!(
        spec["description"].is_string(),
        "{operation} 未声明响应 {status} 或缺少响应描述"
    );
    if let Some(headers) = spec["headers"].as_object() {
        for (name, header) in headers {
            let value = response
                .headers()
                .get(name)
                .map(|h| h.to_str().expect("响应头"));
            check_scalar(operation, resolve(header), value, name);
        }
    }
    if status == StatusCode::UNAUTHORIZED
        && spec["content"].get("application/problem+json").is_some()
    {
        assert!(
            spec["headers"].get("WWW-Authenticate").is_some(),
            "{operation} 缺少认证挑战契约"
        );
        assert!(
            response.headers().contains_key(header::WWW_AUTHENTICATE),
            "{operation} 缺少认证挑战"
        );
    }

    if head || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED) {
        let (parts, body) = response.into_parts();
        assert!(
            spec.get("content").is_none() && to_bytes(body, 0).await.is_ok(),
            "{operation} {status} 不应包含正文"
        );
        return (Response::from_parts(parts, Body::empty()), Value::Null);
    }
    let Some(schema) = json_schema(
        operation,
        spec,
        response.headers().get(header::CONTENT_TYPE),
    ) else {
        // SSE、二进制和插件透传不预读正文，保留流式交付与取消语义
        return (response, Value::Null);
    };
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 16 * 1024 * 1024)
        .await
        .expect("读取 JSON 响应体");
    let mut decoded = Vec::new();
    let data = if parts
        .headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|encoding| encoding == "gzip")
    {
        flate2::read::GzDecoder::new(bytes.as_ref())
            .read_to_end(&mut decoded)
            .expect("解压 JSON 响应");
        &decoded[..]
    } else {
        &bytes[..]
    };
    let value = serde_json::from_slice(data).expect("JSON 响应体");
    validate(operation, schema, &value);
    (Response::from_parts(parts, Body::from(bytes)), value)
}

fn check_input(operation: &str, schema: &Value, input: &Value, output: &Value) {
    // 批量操作的 HTTP 200 也可能含无效输入。每个不合规项必须在原位置返回 422。
    for error in validator(schema).iter_errors(input) {
        let rejected = error
            .instance_path()
            .as_str()
            .split('/')
            .nth(1)
            .and_then(|index| index.parse::<usize>().ok())
            .is_some_and(|index| {
                input.is_array()
                    && output["items"][index]["status"] == "failed"
                    && output["items"][index]["problem"]["status"] == 422
            });
        assert!(
            rejected,
            "{operation} 请求不符合契约 {}",
            error.schema_path()
        );
    }
}

pub(crate) async fn check_contract(mut request: Request, next: Next) -> Response {
    if !is_control_path(request.uri().path()) {
        return next.run(request).await;
    }
    let uri = request.uri().clone();
    let method = request.method().clone();
    let Some((path, params)) = lookup(uri.path()).await else {
        let response = next.run(request).await;
        assert!(
            response.status() == StatusCode::NOT_FOUND || method == Method::OPTIONS,
            "未声明控制面路由 {method}"
        );
        return response;
    };
    let op = &API["paths"][path][method.as_str().to_ascii_lowercase()];
    let Some(operation) = op["operationId"].as_str() else {
        let response = next.run(request).await;
        assert!(
            response.status() == StatusCode::METHOD_NOT_ALLOWED
                || method == Method::OPTIONS
                || (method == Method::HEAD && API["paths"][path]["get"].is_object()),
            "未声明操作 {method} {path}"
        );
        return response;
    };

    let headers = request.headers().clone();
    let has_body = request.body().size_hint().exact() != Some(0);
    // 仅记录处理器实际读取的 JSON，未通过鉴权的请求不应触发正文读取
    let bytes = Arc::new(Mutex::new(Vec::new()));
    if has_body
        && headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v.as_bytes().starts_with(b"application/json"))
    {
        let copy = Arc::clone(&bytes);
        request = request.map(|body| {
            Body::new(body.map_frame(move |frame| {
                if let Some(data) = frame.data_ref() {
                    copy.lock().unwrap().extend_from_slice(data);
                }
                frame
            }))
        });
    }
    let response = next.run(request).await;
    let (response, output) = check_response(operation, op, response, method == Method::HEAD).await;
    // 故意提交无效输入的用例只验证错误响应
    if response.status().is_success() {
        check_parameters(
            operation,
            op,
            &params,
            uri.query().unwrap_or_default(),
            &headers,
        );
        let request = resolve(&op["requestBody"]);
        if has_body {
            if let Some(schema) = json_schema(operation, request, headers.get(header::CONTENT_TYPE))
            {
                let value = serde_json::from_slice(&bytes.lock().unwrap()).expect("JSON 请求体");
                check_input(operation, schema, &value, &output);
            }
        } else {
            assert!(request["required"] != true, "{operation} 缺少请求体");
        }
    }
    response
}
