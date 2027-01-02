//! 从管理端的实际路由、请求与响应类型导出 OpenAPI 3.2.1 契约

mod problems;

use crate::admin::{self, accounts, client_keys, settings};
use gateway_admin::model::problem::Problem;
use serde_json::{Value, json};
use utoipa::{OpenApi, ToSchema};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "CPR Admin API",
        version = "1",
        description = "管理端、认证和 Key 自助用量接口"
    ),
    components(schemas(Problem))
)]
struct AdminApi;

// 设置和密钥的 Serde 共用类型允许写入时省略默认值，读取时总会输出这些字段，
// 包括值为 null 的字段。只为发生变化的引用派生响应类型，保留原始请求定义。
// 仅用于无递归且无 skip_serializing_if 的视图。
fn complete_view(schema: &mut Value, schemas: &mut Value) {
    if let Some(name) = schema["$ref"]
        .as_str()
        .and_then(|s| s.strip_prefix("#/components/schemas/"))
    {
        let mut view = schemas[name].clone();
        complete_view(&mut view, schemas);
        if view != schemas[name] {
            let output = format!("{name}Output");
            schemas[&output] = view;
            schema["$ref"] = json!(format!("#/components/schemas/{output}"));
        }
        return;
    }
    if let Some(parts) = schema.get_mut("allOf").and_then(Value::as_array_mut) {
        for part in parts {
            complete_view(part, schemas);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(item) = schema.get_mut(key).filter(|value| value.is_object()) {
            complete_view(item, schemas);
        }
    }
    if let Some(fields) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for field in fields.values_mut() {
            complete_view(field, schemas);
        }
        let required = fields.keys().cloned().collect::<Vec<_>>();
        if schema["required"].as_array().map(Vec::len) != Some(required.len()) {
            schema["required"] = json!(required);
        }
    }
}

/// 生成与当前二进制对应的接口契约，供构建和行为测试共用
#[must_use]
pub fn admin_openapi() -> Value {
    let mut api = AdminApi::openapi();
    for module in [
        crate::auth::openapi(),
        crate::key_usage::openapi(),
        admin::account_groups::openapi(),
        admin::accounts::openapi(),
        admin::backups::openapi(),
        admin::client_key_usage_openapi(),
        admin::client_keys::openapi(),
        admin::observability::openapi(),
        admin::plugins_openapi(),
        admin::proxies::openapi(),
        admin::settings::openapi(),
        admin::system::openapi(),
    ] {
        if let (Some(existing), Some(incoming)) = (&api.components, &module.components) {
            for (name, schema) in &incoming.schemas {
                if let Some(prev) = existing.schemas.get(name) {
                    assert!(prev == schema, "管理接口类型同名但定义不同 {name}");
                }
            }
        }
        api.merge(module);
    }
    // utoipa 6 的 3.2 模式序列化为 3.2.0。OAS 补丁版本共享相同的功能集。
    api.openapi = utoipa::openapi::OpenApiVersion::Version32;
    let mut doc = serde_json::to_value(api).expect("序列化管理 API");
    doc["openapi"] = json!("3.2.1");
    let schemas = &mut doc["components"]["schemas"];
    // 账号只有额度设置共用写入结构，其他字段可能受 skip_serializing_if 控制。
    for path in [
        format!("/{}", settings::RuntimeSettingsView::name()),
        format!("/{}", client_keys::ClientKeyView::name()),
        format!(
            "/{}/properties/quotaSettings",
            accounts::AccountView::name()
        ),
    ] {
        let mut view = schemas.pointer_mut(&path).expect("缺少响应定义").take();
        complete_view(&mut view, schemas);
        *schemas.pointer_mut(&path).unwrap() = view;
    }
    // Serde 的带标签枚举拒绝未声明字段。等 oneOf 和 flatten 的 allOf
    // 合并完各自的合法字段后再检查，避免拒绝设备请求的公共字段。
    for name in ["LoginRequest", "SignOutRequest"] {
        let request = schemas.get_mut(name).expect("缺少鉴权请求定义");
        request["unevaluatedProperties"] = json!(false);
    }
    problems::add_variants(schemas);
    doc["components"]["securitySchemes"] = json!({
        "session": {"type":"apiKey","in":"cookie","name":crate::session::NAME},
        "refresh": {"type":"apiKey","in":"cookie","name":crate::session::REFRESH_NAME},
        "adminKey": {"type":"apiKey","in":"header","name":"x-api-key"}
    });
    doc["security"] = json!([{"session":[]},{"adminKey":[]}]);
    add_response_contracts(&mut doc);
    doc
}

fn add_response_contracts(doc: &mut Value) {
    doc["components"]["headers"]["RequestId"] = json!({
        "description": "控制面固定的追踪头别名，配置自定义头时仍可读取",
        "schema": {"type":"string"}
    });
    let request_id = json!({"$ref":"#/components/headers/RequestId"});
    let problem = json!({
        "headers": {"x-request-id": request_id},
        "description": "管理端错误，详见 API 参考和错误目录",
        "content": {"application/problem+json":{"schema":{"$ref":"#/components/schemas/Problem"}}}
    });
    let mut unauthorized = problem.clone();
    unauthorized["headers"]["WWW-Authenticate"] = json!({
        "required":true, "schema":{"type":"string", "const":admin::wire::AUTH_CHALLENGE}
    });
    doc["components"]["responses"] = json!({"Problem": problem, "Unauthorized": unauthorized});
    let error_ref = json!({"$ref":"#/components/responses/Problem"});
    let unauthorized_ref = json!({"$ref":"#/components/responses/Unauthorized"});
    for (url, path) in doc["paths"].as_object_mut().unwrap() {
        for op in path.as_object_mut().unwrap().values_mut() {
            let has_input = op.get("requestBody").is_some() || op.get("parameters").is_some();
            let responses = op["responses"].as_object_mut().unwrap();
            for (status, response) in responses.iter_mut() {
                if response.get("$ref").is_some() {
                    continue;
                }
                if let Some(stream) = response.pointer_mut("/content/text~1event-stream") {
                    describe_event_stream(stream, url);
                }
                if response.get("description").is_none() {
                    let reason = status
                        .parse::<axum::http::StatusCode>()
                        .ok()
                        .and_then(|code| code.canonical_reason())
                        .unwrap_or("Other responses");
                    response["description"] = json!(reason);
                }
                response["headers"]["x-request-id"] = request_id.clone();
            }
            if responses.contains_key("default") {
                continue;
            }
            responses
                .entry("401")
                .or_insert_with(|| unauthorized_ref.clone());
            if has_input {
                for status in ["400", "422"] {
                    responses.entry(status).or_insert_with(|| error_ref.clone());
                }
            }
            responses
                .entry("default")
                .or_insert_with(|| error_ref.clone());
        }
    }
}

/// itemSchema 描述解析后的单条 SSE 事件，data 在线上始终是字符串。
/// 宿主事件的正文按各处理函数声明的 JSON 类型解析，插件转发保留原始数据。
fn describe_event_stream(stream: &mut Value, url: &str) {
    let mut data = json!({"type": "string"});
    if let Some(payload) = stream.as_object_mut().unwrap().remove("schema") {
        data["contentMediaType"] = json!("application/json");
        data["contentSchema"] = payload;
    }
    let mut event = json!({
        "type": "object",
        "required": ["data"],
        "properties": {
            "data": data,
            "id": {"type": "string"},
            "event": {"type": "string"},
            "retry": {"type": "integer", "minimum": 0}
        }
    });
    if url == admin::system::UPDATE_EVENT_STREAM_PATH {
        event["properties"]["event"]["const"] = json!(admin::system::UPDATE_EVENT);
        event["required"] = json!(["event", "id", "data"]);
    }
    stream["itemSchema"] = event;
}
