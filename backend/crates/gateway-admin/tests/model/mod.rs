//! 模型模块测试：镜像 src/model/ 中带逻辑的模块

mod account_groups;
mod account_schedules;
mod audit;
mod backup;
mod client_keys;
mod observability;
mod plugin_provider;
mod plugins;
#[path = "../../tasks/problem_catalog.rs"]
mod problem_catalog;
mod provider_credentials;
mod quota_forecast;
mod retention;
mod settings;

#[test]
fn frontend_problem_catalog_matches_admin_errors() {
    problem_catalog::check();
}
