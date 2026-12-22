//! 请求写入和用量查询共享的上游展示耗时，只映射已支持的毫秒指标

use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpstreamTimingExtensions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) model_ttft_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) model_generation_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pre_visible_inference_ms: Option<f64>,
}

impl UpstreamTimingExtensions {
    pub(super) fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}
