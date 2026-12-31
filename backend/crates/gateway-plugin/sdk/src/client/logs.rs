//! 受管插件日志，沿用宿主脱敏和限速策略

use super::{Logs, callback::control_call};
use crate::{PluginFault, call::host};

impl Logs<'_> {
    /// 提交固定事件与有界字段，未进入日志队列时不重试
    pub async fn record(self, request: host::LogRequest) -> Result<host::LogResult, PluginFault> {
        control_call(self.0, host::LOG, request).await
    }
}
