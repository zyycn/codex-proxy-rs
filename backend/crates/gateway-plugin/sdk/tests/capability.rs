//! 扩展点的稳定标识、版本、阶段与挂载合同对无 IO 依赖的调用方同样可用

use gateway_plugin_sdk::{BindingKind, Capability, Stage};

#[test]
fn every_capability_has_one_binding_kind_and_the_same_wire_identifier() {
    use BindingKind::{Authentication, Observer, Registration, Request};
    let expected = [
        (Capability::FrontendAuthentication, Authentication),
        (Capability::Scheduler, Request),
        (Capability::ModelRouter, Request),
        (Capability::ModelCatalog, Registration),
        (Capability::Provider, Registration),
        (Capability::RetryPolicy, Request),
        (Capability::Middleware, Request),
        (Capability::UpstreamAdapter, Request),
        (Capability::Observer, Observer),
        (Capability::CommandLine, Registration),
        (Capability::Management, Registration),
        (Capability::Maintenance, Registration),
    ];
    assert_eq!(Capability::ALL, expected.map(|(capability, _)| capability));
    for (capability, kind) in expected {
        assert_eq!(capability.binding_kind(), kind);
        assert_eq!(
            serde_json::to_value(capability).unwrap(),
            capability.identifier()
        );
        assert!(!capability.accepts_stages(&[]));
        assert!(!capability.accepts_stages(&[Stage::PublicManagement]));
        let stages = capability.allowed_stages();
        assert!(capability.accepts_stages(stages));
        assert!(!capability.accepts_stages(&[stages[0], stages[0]]));
        if capability != Capability::Middleware {
            assert_eq!(stages, capability.fixed_stages());
            assert_eq!(stages.len(), 1);
        }
    }
    assert_eq!(Capability::Scheduler.contract_versions(), &[6]);
}

#[test]
fn only_middleware_can_choose_multiple_mounts() {
    let middleware = Capability::Middleware;
    let mounts = [
        Stage::Outbound,
        Stage::Request,
        Stage::Attempt,
        Stage::Service,
        Stage::WebSocket,
        Stage::Http,
    ];
    assert!(middleware.fixed_stages().is_empty());
    assert!(middleware.accepts_stages(&mounts));
    for mount in mounts {
        assert!(middleware.accepts_stages(&[mount]));
        assert!(!middleware.accepts_stages(&[mount, Stage::Registration]));
    }
    assert!(!Capability::Scheduler.accepts_stages(&[Stage::Scheduling, Stage::Http]));
}
