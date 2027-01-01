//! 记录请求时延和网关资源，采样过程与报告渲染分离。

mod requests;
mod resources;

pub(crate) use requests::{Metrics, Timing};
pub(crate) use resources::Resources;
