//! 执行引擎各阶段与端口合同的测试入口

pub(crate) mod account_protection;
mod admission;
mod connection;
mod continuation;
mod coordinator;
mod execution;
mod extensions;
mod middleware;
mod policy;
mod provider;
mod recent_request_persistence;
mod response_control;
mod retry;
mod scheduling;

use gateway_core::engine::AttemptTrigger;

#[test]
fn attempt_trigger_names_should_match_ops_event_contract() {
    assert_eq!(AttemptTrigger::AccountRetry.as_str(), "account_retry");
}
