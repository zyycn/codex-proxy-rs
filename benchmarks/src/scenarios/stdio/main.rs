//! 单个真实插件进程下的 stdio 传输、混合排队与取消基准

mod measure;
mod session;
mod telemetry;
mod worker;

use std::{env, ffi::OsStr, time::Duration};

use anyhow::{Result, bail};
use clap::Parser;
use gateway_plugin_runtime::RpcLimits;

const MIB: usize = 1024 * 1024;
const FRAME_SIZE: usize = 128 * 1024;
const FRAMES: u8 = 4;

#[derive(Parser)]
struct Args {
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
    iterations: u32,
    #[arg(long, value_parser = clap::value_parser!(u32).range(2..=16))]
    concurrency: u32,
    /// 宿主 Call 分片上限（KiB）。0 关闭，省略时使用 Runtime 默认值
    #[arg(long, value_parser = chunk_kib)]
    call_chunk_kib: Option<usize>,
}

fn chunk_kib(input: &str) -> Result<usize, &'static str> {
    match input.parse() {
        Ok(size @ (0 | 16 | 64 | 128 | 256)) => Ok(size),
        _ => Err("允许的 Call 分片大小为 0、16、64、128 或 256 KiB"),
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    if env::current_exe()?.file_name() == Some(OsStr::new(session::WORKER)) {
        return worker::run().await;
    }
    // Cargo 的无参测试和未指定负载的 bench 不启动插件
    if env::args_os().skip(1).all(|arg| arg == "--bench") {
        return Ok(());
    }
    let args = Args::parse_from(env::args_os().filter(|arg| arg != "--bench"));
    let mut observations = telemetry::listen()?;
    // 解包和握手期间也可能中断，先订阅，取得会话后统一关停
    #[cfg(unix)]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    #[cfg(unix)]
    let interrupted = interrupt.recv();
    #[cfg(not(unix))]
    let interrupted = tokio::signal::ctrl_c();
    let cache = tempfile::tempdir()?;
    let mut limits = RpcLimits::default();
    if let Some(kib) = args.call_chunk_kib {
        limits.call_chunk_bytes = kib * 1024;
    }
    let expected_chunk_bytes = limits.call_chunk_bytes;
    let session = session::start(cache.path(), limits).await?;
    let result = tokio::select! {
        biased;
        _ = interrupted => Err(anyhow::anyhow!("stdio 基准已中断")),
        result = measure::run(&session, args, &mut observations, expected_chunk_bytes) => result,
    };
    session.shutdown(Duration::from_secs(3)).await;
    if session.is_ready() {
        bail!("子进程未停止")
    }
    cache.close()?;
    println!("{}", result?);
    Ok(())
}
