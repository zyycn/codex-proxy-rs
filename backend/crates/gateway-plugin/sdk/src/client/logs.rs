//! 受管插件日志，沿用宿主脱敏和限速策略

use super::{Logs, callback::resource_methods};
use crate::call::host;

impl Logs<'_> {
    resource_methods! {
        /// 提交固定事件与有界字段，未进入日志队列时不重试
        fn record(request: host::LogRequest) -> host::LogResult = control_call(host::LOG);
    }
}
