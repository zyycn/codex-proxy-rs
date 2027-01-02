//! 保留管理端错误检查命令，委托给持有 HTTP 契约的 API 集成测试

use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    if std::env::args().skip(1).ne(["--check"]) {
        eprintln!("指定 --check 校验管理接口，导出契约请使用 gateway-api 的 admin_openapi");
        return ExitCode::FAILURE;
    }

    // 让错误和批量结果使用真实路由的请求、响应验证，不再维护独立的前端错误清单。
    let status = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "test",
            "--locked",
            "-p",
            "gateway-api",
            "--features",
            "openapi",
            "--test",
            "main",
            "--",
            "admin::",
            "auth::",
            "key_usage::",
            "architecture::openapi",
        ])
        .status()
        .expect("运行管理接口契约测试");
    if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
