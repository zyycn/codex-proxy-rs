//! 验证上游发送状态在请求记录与诊断中的取值

use gateway_core::upstream::UpstreamSendState;

#[test]
fn upstream_send_states_have_distinct_record_values() {
    assert_eq!(UpstreamSendState::NotSent.as_str(), "not_sent");
    assert_eq!(UpstreamSendState::Sent.as_str(), "sent");
    assert_eq!(UpstreamSendState::Ambiguous.as_str(), "ambiguous");
}
