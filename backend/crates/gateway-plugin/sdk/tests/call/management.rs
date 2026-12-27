//! 验证管理请求头、页面目录与命令行参数的序列化合同

use gateway_plugin_sdk::call::management::{
    CommandRegistration, CommandResult, CommandValue, ManagementPage, ManagementRegistration,
    ManagementRequest, ManagementResponse,
};
use serde_json::json;

#[test]
fn management_headers_default_to_empty_and_require_base64_values() {
    let mut request =
        json!({"method":"POST","path":"report","query":"","content_type":"application/json"});
    let parsed: ManagementRequest = serde_json::from_value(request.clone()).unwrap();
    assert!(parsed.headers.is_empty());
    request["headers"] = json!([{"name":"cookie","value":"YT0x"}]);
    let parsed: ManagementRequest = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(parsed.headers[0].name, "cookie");
    assert_eq!(parsed.headers[0].value, b"a=1");
    request["headers"][0]["value"] = json!([97, 61, 49]);
    assert!(serde_json::from_value::<ManagementRequest>(request.clone()).is_err());
    request["headers"] = json!({"cookie":"a=1"});
    assert!(serde_json::from_value::<ManagementRequest>(request).is_err());

    let response = serde_json::from_value::<ManagementResponse>(
        json!({"status":200,"content_type":"text/html","extra":true}),
    )
    .unwrap();
    assert!(response.headers.is_empty());
}

#[test]
fn management_directory_defaults_and_page_description_round_trip() {
    let registration: ManagementRegistration = serde_json::from_value(json!({
        "routes":[{"method":"POST","path":"report","response_content_types":["application/json"]}],
        "resources":[{"path":"index.html"}],"pages":[{"id":"report","title":"报告","entry":"index.html"}],
    })).unwrap();
    assert!(!registration.resources[0].public);
    assert!(registration.pages[0].description.is_none());
    let page = json!({
        "id":"report", "title":"报告", "description":"查看请求处理状态",
        "entry":"index.html", "icon":null
    });
    let parsed: ManagementPage = serde_json::from_value(page.clone()).unwrap();
    assert_eq!(parsed.description.as_deref(), Some("查看请求处理状态"));
    assert_eq!(serde_json::to_value(parsed).unwrap(), page);
}

#[test]
fn command_values_preserve_types_and_portable_numeric_boundaries() {
    for value in [
        CommandValue::Bool(false),
        CommandValue::String("private-argument".into()),
        CommandValue::Int(i32::MIN),
        CommandValue::Int64(i64::MAX),
        CommandValue::Float64(0.25),
        CommandValue::Duration(-1_500_000_000),
    ] {
        let encoded = serde_json::to_vec(&value).unwrap();
        assert!(serde_json::from_slice::<CommandValue>(&encoded).unwrap() == value);
    }
    for invalid in [
        json!({"type":"int","value":2147483648_i64}),
        json!({"type":"duration","value":0.5}),
        json!({"type":"bool","value":"true"}),
    ] {
        assert!(serde_json::from_value::<CommandValue>(invalid).is_err());
    }
}

#[test]
fn command_descriptors_values_and_results_ignore_extra_fields() {
    let registration = json!({"commands":[{
        "name":"login", "description":"登录", "extra":true, "parameters":[{
            "name":"timeout", "description":"等待时长", "value_type":"duration",
            "default":{"type":"duration","value":30_000_000_000_i64}
        }]
    }]});
    let value: CommandRegistration = serde_json::from_value(registration).unwrap();
    assert_eq!(value.commands[0].name, "login");
    assert!(matches!(
        value.commands[0].parameters[0].default,
        Some(CommandValue::Duration(30_000_000_000))
    ));
    assert!(
        serde_json::from_value::<CommandValue>(
            json!({"type":"string","value":"test","extra":true})
        )
        .unwrap()
            == CommandValue::String("test".into())
    );
    let result: CommandResult = serde_json::from_value(
        json!({"stdout":"out\n","stderr":"err\n","exit_code":17,"extra":true}),
    )
    .unwrap();
    assert_eq!(result.exit_code, 17);
    assert!(result.accounts.is_empty());
    assert!(
        serde_json::from_value::<CommandResult>(json!({"stdout":"","stderr":"","exit_code":256}))
            .is_err()
    );
}
