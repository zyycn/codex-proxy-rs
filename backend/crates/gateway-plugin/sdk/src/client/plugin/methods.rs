//! 每种能力的必需方法、传输方式和类型化分派从同一处声明

use crate::{
    Capability, Stage,
    call::{
        catalog, frontend_authentication as frontend, host, management, middleware, observation,
        policy, provider, upstream_adapter,
    },
};

use super::{
    Empty, Method,
    typed::{
        decode_metadata, decode_metadata_without_payload, decode_payload, decode_upstream,
        encode_metadata, encode_metadata_with_payload, encode_payload, encode_stream,
    },
};

// 与清单固定阶段不同的调用显式指定阶段
macro_rules! required_methods {
    ($($capability:ident {
        $($(#[$doc:meta])* $method:ident($name:expr $(, $stage:ident)?) : $input:ty => $output:ty, $decode:ident, $encode:ident;)+
    })+) => {
        $($(
            $(#[$doc])*
            pub const $method: Method<$input, $output> = Method::new(
                $name,
                Some(Capability::$capability),
                required_methods!(@stages $capability $(, $stage)?),
                $decode,
                $encode,
            );
        )+)+

        pub(super) const fn required(capability: Capability) -> &'static [&'static str] {
            match capability {
                $(Capability::$capability => &[$($name,)+],)+
                // 中间件各挂载共享一个处理器，由 MiddlewareInput 自行解码
                Capability::Middleware => &[middleware::HANDLE_METHOD],
            }
        }
    };
    (@stages $capability:ident) => { Capability::$capability.fixed_stages() };
    (@stages $capability:ident, $stage:ident) => { &[Stage::$stage] };
}

required_methods! {
    FrontendAuthentication {
        FRONTEND_IDENTIFIER("frontend_auth.identifier", Registration):
            Empty => frontend::FrontendAuthenticationIdentifier, decode_metadata_without_payload, encode_metadata;
        FRONTEND_AUTHENTICATE("frontend_auth.authenticate"):
            frontend::FrontendAuthenticationRequest => frontend::FrontendAuthenticationResult, decode_payload, encode_payload;
    }
    Scheduler {
        SCHEDULE_ACCOUNT("policy.schedule_account"):
            policy::AccountScheduleRequest => policy::AccountScheduleDecision, decode_metadata_without_payload, encode_metadata;
    }
    ModelRouter {
        ROUTE_MODEL("policy.route_model"):
            policy::ModelRouteRequest => policy::ModelRouteDecision, decode_metadata, encode_metadata;
    }
    ModelCatalog {
        MODEL_CATALOG_REGISTER_V2("model_catalog.register"):
            Empty => catalog::ModelCatalogRegistrationV2, decode_metadata_without_payload, encode_payload;
    }
    Provider {
        PROVIDER_REGISTER(provider::REGISTER_METHOD):
            Empty => provider::ProviderRegistration, decode_metadata_without_payload, encode_payload;
        PROVIDER_EXECUTE(provider::EXECUTE_METHOD, Upstream):
            provider::ProviderRequest => Empty, decode_upstream, encode_stream;
    }
    RetryPolicy {
        RETRY_DECISION("policy.retry_decision"):
            policy::RetryDecisionRequest => policy::RetryDecision, decode_metadata_without_payload, encode_metadata;
    }
    UpstreamAdapter {
        UPSTREAM_ADAPTER_REGISTER(upstream_adapter::REGISTER_METHOD, Registration):
            Empty => upstream_adapter::UpstreamAdapterRegistration, decode_metadata_without_payload, encode_payload;
        UPSTREAM_ADAPTER_EXECUTE(upstream_adapter::EXECUTE_METHOD):
            upstream_adapter::UpstreamAdapterRequest => Empty, decode_upstream, encode_stream;
    }
    Observer {
        OBSERVE("observer.observe"):
            observation::Event => Empty, decode_metadata, encode_metadata;
    }
    CommandLine {
        COMMAND_LINE_REGISTER("command_line.register", Registration):
            Empty => management::CommandRegistration, decode_metadata_without_payload, encode_payload;
        COMMAND_LINE_EXECUTE("command_line.execute"):
            management::CommandInvocation => management::CommandResult, decode_payload, encode_payload;
    }
    Management {
        MANAGEMENT_REGISTER("management.register", Registration):
            Empty => management::ManagementRegistration, decode_metadata_without_payload, encode_payload;
        MANAGEMENT_HANDLE("management.handle"):
            management::ManagementRequest => management::ManagementResponse, decode_metadata, encode_metadata_with_payload;
    }
    Maintenance {
        /// 启用、恢复、配置变化及周期补偿共用的幂等入口，通知不代表逐条事件
        RECONCILE("plugin.reconcile"):
            Empty => Empty, decode_metadata_without_payload, encode_metadata;
    }
}

/// 自定义 HTTP 与 WebSocket 端点可独立执行，也可与标准模型执行共存
pub const PROVIDER_SERVE: Method<provider::EndpointRequest, Empty> = Method::new(
    provider::SERVE_METHOD,
    Some(Capability::Provider),
    &[Stage::Upstream],
    decode_upstream,
    encode_stream,
);

/// 登录回调只随显式注册的回调路由启用，不能接收管理 API 的请求体
pub const MANAGEMENT_CALLBACK: Method<
    management::ManagementRequest,
    management::ManagementResponse,
> = Method::new(
    "management.callback",
    Some(Capability::Management),
    &[Stage::PublicManagement],
    decode_metadata_without_payload,
    encode_metadata_with_payload,
);

/// 私有状态迁移由命名空间声明启用，不占用扩展项
pub const STATE_MIGRATE: Method<host::StateMigrationRequest, host::StateMigrationResult> =
    Method::new(
        "plugin.state.migrate",
        None,
        &[Stage::Configuration],
        decode_payload,
        encode_payload,
    );
