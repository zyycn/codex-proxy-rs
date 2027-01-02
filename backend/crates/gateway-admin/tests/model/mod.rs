//! 模型模块测试：镜像 src/model/ 中带逻辑的模块

mod account_groups;
mod account_schedules;
mod audit;
mod backup;
mod client_keys;
mod observability;
mod plugin_provider;
mod plugins;
mod provider_credentials;
mod quota_forecast;
mod retention;
mod settings;

#[test]
fn public_problem_paths_are_unique() {
    let mut paths = std::collections::HashSet::new();
    for problem in gateway_admin::model::problem::catalog() {
        assert!(
            paths.insert(problem.type_uri),
            "重复的错误类型 {}",
            problem.type_uri
        );
    }
}
