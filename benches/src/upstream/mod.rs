//! 配置回环上游并向基准驱动公布监听地址

mod batch;
mod events;
mod handlers;

use std::io::{self, Write};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::net::TcpListener;

pub(super) use batch::Stats;
pub(crate) const LARGE_INPUT: usize = 8 * 1024 * 1024;

#[derive(Clone, clap::Args, Serialize, Deserialize)]
pub(crate) struct Args {
    #[arg(long, default_value_t = 0)]
    #[serde(skip)]
    port: u16,
    #[arg(long, default_value = "gpt-5.4")]
    pub(super) model: String,
    /// 开始响应前的等待时间
    #[arg(long, default_value_t = 0)]
    first_byte_ms: u64,
    /// 首帧到首个正文分片的额外延迟
    #[arg(long, default_value_t = 0)]
    first_token_ms: u64,
    #[arg(long, default_value_t = 0)]
    chunk_ms: u64,
    /// 要求 Responses input 恰为 8 MiB
    #[arg(long)]
    pub(super) large_input: bool,
    /// 正文净字节数
    #[arg(long, default_value_t = 256)]
    pub(super) bytes: usize,
    #[arg(long, default_value_t = 4)]
    pub(super) chunks: usize,
    #[arg(long, default_value_t = 16)]
    pub(super) input_tokens: u32,
    #[arg(long, default_value_t = 8)]
    pub(super) output_tokens: u32,
    /// 注入 HTTP 错误，200 表示正常
    #[arg(long, default_value_t = 200)]
    status: u16,
    /// 指定分片后切断上游连接，0 表示正常
    #[arg(long, default_value_t = 0)]
    interrupt_after: usize,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Plan {
    pub run: String,
    pub config: Args,
}

pub(crate) async fn run(args: Args) -> Result<()> {
    ensure!(
        (1..=8 * 1024 * 1024).contains(&args.bytes),
        "正文大小须为 1 到 8 MiB 之间的字节数"
    );
    ensure!(
        (1..=args.bytes.min(65536)).contains(&args.chunks) && args.interrupt_after <= args.chunks,
        "分片数量或断流位置无效"
    );
    ensure!(
        args.status == 200 || (400..=599).contains(&args.status),
        "HTTP 状态码仅支持 200、4xx、5xx"
    );
    let listener = TcpListener::bind(("127.0.0.1", args.port)).await?;
    let app = handlers::router(args);
    println!(
        "{}",
        json!({"url": format!("http://{}",listener.local_addr()?)})
    );
    io::stdout().flush()?;
    axum::serve(listener, app).await?;
    Ok(())
}
