//! 在本机独立数据库上执行 Store 基准，每种数据集独立迁移和清理

mod dataset;
mod metrics;
mod scenarios;

use std::env;

use gateway_store::{StorePoolConfig, postgres::connect_and_migrate};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use url::Url;
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = env::args().skip(1).filter(|arg| arg != "--bench");
    // cargo test --all-targets 也会启动 harness=false 的二进制
    let Some(rows) = args.next() else {
        return Ok(());
    };
    let Some(database_url) = env::var("CPR_BENCH_DATABASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
    else {
        eprintln!("跳过数据库基准，未配置 CPR_BENCH_DATABASE_URL");
        return Ok(());
    };
    let rows: u32 = rows.parse()?;
    let dataset = args.next().ok_or("缺少数据集")?;
    let iterations: u32 = args.next().ok_or("缺少采样次数")?.parse()?;
    if !(1_000..=10_000_000).contains(&rows)
        || !(1..=100_000).contains(&iterations)
        || args.next().is_some()
    {
        return Err(
            "用法为 <1000 至 10000000 行> <builtin|mixed|both> <1 至 100000 次采样>".into(),
        );
    }
    let datasets: &[&str] = match dataset.as_str() {
        "both" => &["builtin", "mixed"],
        "builtin" | "mixed" => &[&dataset],
        _ => return Err("数据集无效".into()),
    };
    let mut url = Url::parse(&database_url)?;
    if !matches!(url.scheme(), "postgres" | "postgresql")
        || !matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("仅支持无查询参数的本机 PostgreSQL URL".into());
    }
    let mut control = PgConnection::connect(url.as_str()).await?;
    let mut results = Vec::<Value>::new();
    for &name in datasets {
        let database = format!("cpr_bench_{}", Uuid::new_v4().simple());
        url.set_path(&database);
        eprintln!("{name} · 正在创建 {database}");
        sqlx::query(sqlx::AssertSqlSafe(format!("create database {database}")))
            .execute(&mut control)
            .await?;
        // 删除只针对上条语句成功新建的库，任何场景失败都经过这个出口
        let run = async {
            let config = StorePoolConfig {
                max_connections: 2,
                ..Default::default()
            };
            let pool = connect_and_migrate(url.as_str(), config).await?;
            let result = scenarios::run(&pool, config, name, rows, iterations).await;
            pool.close().await;
            result
        };
        let result = tokio::select! {
            result = run => result,
            _ = tokio::signal::ctrl_c() => Err("数据库基准已中断".into()),
        };
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "drop database {database} with (force)"
        )))
        .execute(&mut control)
        .await?;
        eprintln!("{name} · 已移除 {database}");
        results.extend(result?);
    }
    println!(
        "{}",
        json!({"rows": rows, "iterations": iterations, "results": results})
    );
    Ok(())
}
