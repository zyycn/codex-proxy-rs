//! 账号登录设备的安全展示合同，不携带上游会话标识

use chrono::{DateTime, Utc};

#[derive(Debug, Clone)]
pub struct AccountDevice {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub apps: Vec<String>,
    pub current: bool,
    pub credential_session: bool,
    pub trusted: bool,
    pub can_sign_out: bool,
    pub location: String,
    pub signed_in_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct AccountDevices {
    pub version: String,
    pub devices: Vec<AccountDevice>,
    pub checked_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub enum DeviceSignOut {
    One(String),
    All,
}

#[derive(Debug, Clone)]
pub struct DeviceSignOutProblem {
    pub code: &'static str,
    pub message: &'static str,
}

#[derive(Debug, Clone, Default)]
pub struct DeviceSignOutResult {
    /// 仅统计重新查询后已确认消失的会话
    pub completed: usize,
    /// 官方全局登出已接受，传播完成时间与实际影响数量由上游决定
    pub all_requested: bool,
    pub problem: Option<DeviceSignOutProblem>,
}
