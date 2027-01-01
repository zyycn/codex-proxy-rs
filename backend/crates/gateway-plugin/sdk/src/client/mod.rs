//! 可选的插件侧异步传输与会话辅助；SDK 不启动网关服务

mod affinity;
mod backup;
mod callback;
mod data;
mod domains;
mod frame;
mod http;
mod keys;
mod logs;
mod middleware;
mod models;
mod pending_read;
mod plugin;
mod provider;
mod queues;
mod resources;
mod services;
mod session;
mod state;
mod upstream_adapter;
mod usage;

pub use backup::BackupArchive;
pub use domains::*;
pub use frame::{
    CallTransport, CallWriter, EncodedFrame, FrameBudget, PreparedCall, read_frame, validate_frame,
    write_frame,
};
pub use http::{HostHttpBody, HostHttpResponse};
pub use middleware::{
    HttpBody, HttpCall, HttpFrame, HttpNext, HttpRequest, HttpResponse, MiddlewareBody,
    MiddlewareBodySender, MiddlewareCall, MiddlewareInput, MiddlewareNext, MiddlewareOutput,
    MiddlewarePlugin, MiddlewareRequest, MiddlewareResponse, MiddlewareResult, OutboundCall,
    OutboundNext, OutboundRequest, RequestCall, ServiceCall, ServiceNext, ServiceResponse,
    TypedServiceCall, WebSocketCall, WebSocketDirection, WebSocketKind, WebSocketMessage,
    WebSocketNext, WebSocketPayload, WebSocketSender, WebSocketSession,
};
pub use models::ModelStream;
pub use plugin::{
    AuthorError, ComposedPlugin, Empty, Method, PluginBuilder, TypedCall, TypedReply, methods,
};
pub use session::{
    CallCancellation, CallDeadline, CallDeadlinePause, CallFuture, CallReply, HostClient,
    HostReply, PluginCall, PluginHandler, PluginSession, PullResponseFuture, PullResponseStream,
    ResponseStream, SessionConfig, SessionError, StreamSender,
};
pub use upstream_adapter::{UpstreamWebSocket, UpstreamWebSocketUpgrade};
pub use usage::UsageReader;
