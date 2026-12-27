//! 实验性插件线协议；不依赖网关领域或基础设施类型

mod budget;
pub mod call;
mod capability;
#[cfg(feature = "io")]
pub mod client;
mod context;
mod error;
mod header;
mod http;
mod manifest;
mod message;

pub use budget::{CallBudgetError, CallBudgetSource, CallBudgets, ResolvedCallBudgets};
pub use capability::{Capability, ContributionDeclaration, Contributions, FailurePolicy, Stage};
pub use context::{CallContext, Handshake, RequestContext};
pub use error::{ErrorCode, FaultResponse, PluginFault, SendState};
pub use header::FrameHeader;
pub use manifest::{
    Engines, MANIFEST_VERSION, Manifest, ManifestError, Package, PackageTarget, PluginIcon,
    PluginIconVariants, RuntimeKind, StateNamespace, valid_package_path,
};
pub use message::{Frame, FrameError, MAX_STREAM_EVENT_BYTES, Message, PROTOCOL_VERSION};
