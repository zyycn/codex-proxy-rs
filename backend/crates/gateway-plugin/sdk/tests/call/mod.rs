//! 插件各类调用数据合同的测试入口

mod catalog;
mod data;
mod frontend_authentication;
mod host;
mod key_budgets;
mod management;
mod middleware;
mod observation;
mod policy;
mod provider;
mod upstream_adapter;

fn assert_rejects_unknown_field<T: serde::de::DeserializeOwned>(mut wire: serde_json::Value) {
    serde_json::from_value::<T>(wire.clone()).unwrap();
    wire["extra"] = serde_json::json!(true);
    assert!(
        serde_json::from_value::<T>(wire).is_err(),
        "{}",
        std::any::type_name::<T>()
    );
}
