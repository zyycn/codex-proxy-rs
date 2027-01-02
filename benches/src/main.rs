//! 本机隔离基准入口。负载生成器、网关与上游分别运行在独立进程。

use anyhow::Result;
use clap::{Parser, Subcommand};

mod driver;
mod environment;
mod metrics;
mod reports;
mod runner;
mod scenarios;
mod upstream;

#[derive(Parser)]
#[command(about = "使用本机回环服务验证网关性能和计费")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 小规模运行 Core、数据库及请求基准
    Quick(runner::Quick),
    /// 使用内存端口测量 Core 算法和分配量
    Core(runner::Core),
    /// 为本轮创建隔离 PostgreSQL 并测量 Store 接口
    Database(runner::Database),
    /// 在独立 SDK 子进程上测量单会话 stdio 传输、首帧与取消确认
    Stdio(runner::StdioBench),
    /// 使用自带的 SDK 透传进程测量真实网关插件矩阵
    Middleware(runner::Middleware),
    /// 请求链路，可通过 --plugin 加入样例插件
    Request(runner::Request),
    /// 按持续时间运行并采样网关资源
    Soak(runner::Request),
    /// 以同一个客户端交替测量两个版本的请求链路
    Compare(runner::Compare),
    /// 仅启动回环上游
    Upstream(upstream::Args),
    /// 仅向回环测试网关发送请求
    RequestDriver(driver::Args),
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Upstream(args) => upstream::run(args).await,
        Command::RequestDriver(args) => driver::run(args).await,
        command => tokio::select! {
            result = runner::run(command) => result,
            signal = tokio::signal::ctrl_c() => {
                signal?;
                anyhow::bail!("基准已中断")
            }
        },
    }
}
