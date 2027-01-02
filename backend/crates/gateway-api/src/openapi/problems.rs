//! 按错误目录细化 Problem Details 与字段校验参数

use gateway_admin::model::{AdminErrorKind, problem::catalog};
use serde_json::{Value, json};

pub(super) fn add_variants(schemas: &mut Value) {
    let mut problems = Vec::new();
    let mut violations = Vec::new();
    for spec in catalog() {
        let field = spec.type_uri.starts_with("/problems/validation/");
        let mut properties = json!({"type": {"const": spec.type_uri}});
        if field {
            properties["pointer"] = json!({"type":"string","format":"json-pointer"});
        } else {
            properties["status"] = json!({"const":spec.status});
            properties["title"] = json!({"type":"string","examples":[spec.title]});
        }
        if spec.kind == AdminErrorKind::UpstreamResultUnknown {
            properties["outcome"] = json!({"const":"unknown"});
        }
        if spec.type_uri == "/problems/validation" {
            properties["errors"] = json!({"type":"array","minItems":1,"items":{"$ref":"#/components/schemas/FieldViolation"}});
        }
        if !spec.parameters.is_empty() {
            let mut params = json!({});
            for &(name, ty) in spec.parameters {
                params[name] = match ty {
                    "usize" | "u64" => json!({"type":"integer","minimum":0}),
                    "String" => json!({"type":"string"}),
                    _ => panic!("未声明的公开参数类型 {ty}"),
                };
            }
            properties["params"] = object(params);
            properties["params"]["additionalProperties"] = json!(false);
        }
        if field {
            violations.push(object(properties));
        } else {
            problems.push(object(properties));
        }
    }
    schemas["Problem"]["oneOf"] = Value::Array(problems);
    schemas["FieldViolation"]["oneOf"] = Value::Array(violations);
}

fn object(properties: Value) -> Value {
    let fields = properties.as_object().unwrap().keys().collect::<Vec<_>>();
    json!({"type":"object","required":fields,"properties":properties})
}
