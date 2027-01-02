//! 从管理端错误目录导出 OpenAPI 3.1 组件，生成或校验前端类型清单

use std::fs;

use gateway_admin::model::{AdminErrorKind, problem::ProblemSpec};
use problem_catalog::{entries, parameter_type};
use serde_json::{Value, json};

mod problem_catalog;

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--write") => fs::write(problem_catalog::target(), problem_catalog::typescript())
            .expect("写入前端错误类型清单"),
        Some("--check") => problem_catalog::check(),
        None => println!("{}", openapi(entries())),
        _ => panic!("只支持 --check、--write 或无参数输出 OpenAPI"),
    }
}

fn openapi(entries: impl Iterator<Item = &'static ProblemSpec>) -> Value {
    let mut problems = Vec::new();
    let mut violations = Vec::new();
    for spec in entries {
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
                params[name] = match parameter_type(ty) {
                    "number" => json!({"type":"integer","minimum":0}),
                    _ => json!({"type":"string"}),
                };
            }
            properties["params"] = object(params);
        }
        if field {
            violations.push(object(properties));
        } else {
            problems.push(object(properties));
        }
    }
    json!({
        "openapi":"3.1.0",
        "info":{"title":"Admin API problems","version":"1"},
        "components":{
            "schemas":{"ApiProblem":{"oneOf":problems},"FieldViolation":{"oneOf":violations}},
            "responses":{"Problem":{"description":"Admin request failed","content":{
                "application/problem+json":{"schema":{"$ref":"#/components/schemas/ApiProblem"}}
            }}}
        }
    })
}

fn object(properties: Value) -> Value {
    let fields = properties.as_object().unwrap().keys().collect::<Vec<_>>();
    json!({"type":"object","required":fields,"properties":properties})
}
