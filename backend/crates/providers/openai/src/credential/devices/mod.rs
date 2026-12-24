//! 登录设备管理服务与内部响应解析

mod response;
mod service;

pub(crate) use service::CodexCredentialDevicesService;

use gateway_admin::model::account_devices::DeviceSignOutProblem as DeviceProblem;

fn problem(code: &'static str, message: &'static str) -> DeviceProblem {
    DeviceProblem { code, message }
}
