//! 基准进程拥有的 PostgreSQL 和 Redis 容器，退出时只清理本次创建的资源。

use std::{
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use tokio::time::sleep;

use super::secret;

pub(crate) struct Container {
    id: String,
    pub(super) password: String,
    pub(super) address: String,
}

impl Drop for Container {
    fn drop(&mut self) {
        if !Command::new("docker")
            .args(["rm", "-f", &self.id])
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            eprintln!("请检查临时容器是否已删除 {}", self.id);
        }
    }
}

impl Container {
    pub(crate) async fn postgres() -> Result<Self> {
        Self::start(
            "POSTGRES_PASSWORD",
            "5432",
            &[
                "postgres:18-bookworm",
                "-c",
                "shared_preload_libraries=pg_stat_statements",
            ],
            &["pg_isready", "-h", "127.0.0.1", "-U", "postgres"],
        )
        .await
    }

    pub(super) async fn redis() -> Result<Self> {
        Self::start(
            "REDIS_PASSWORD",
            "6379",
            &[
                "redis:8-alpine",
                "sh",
                "-c",
                "exec redis-server --requirepass \"$REDIS_PASSWORD\"",
            ],
            &[
                "sh",
                "-c",
                "REDISCLI_AUTH=\"$REDIS_PASSWORD\" redis-cli ping | grep -q PONG",
            ],
        )
        .await
    }

    async fn start(key: &str, port: &str, image: &[&str], ready: &[&str]) -> Result<Self> {
        let password = secret();
        let output = Command::new("docker")
            .args([
                "run",
                "--rm",
                "-d",
                "-p",
                &format!("127.0.0.1::{port}"),
                "-e",
                key,
            ])
            .args(image)
            .env(key, &password)
            .stderr(Stdio::inherit())
            .output()?;
        ensure!(output.status.success(), "启动 {} 失败", image[0]);
        let id = String::from_utf8(output.stdout)?.trim().to_owned();
        let mut container = Self {
            id,
            password,
            address: String::new(),
        };
        let address = Command::new("docker")
            .args(["port", &container.id, port])
            .output()?;
        let address = String::from_utf8(address.stdout)?;
        let port: u16 = address
            .trim()
            .strip_prefix("127.0.0.1:")
            .context("容器没有绑定本机回环地址")?
            .parse()?;
        container.address = format!("127.0.0.1:{port}");
        for _ in 0..100 {
            if Command::new("docker")
                .args(["exec", &container.id])
                .args(ready)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?
                .success()
            {
                return Ok(container);
            }
            sleep(Duration::from_millis(150)).await;
        }
        bail!("等待 {} 就绪超时", image[0])
    }

    pub(crate) fn database_url(&self) -> String {
        format!(
            "postgres://postgres:{}@{}/postgres",
            self.password, self.address
        )
    }

    // 只取汇总。观测和账本均为异步写入，必须在网关排空后读取。
    pub(crate) fn totals(&self) -> Result<Value> {
        let result = Command::new("docker")
            .args([
                "exec",
                &self.id,
                "psql",
                "-U",
                "postgres",
                "-XqAtc",
                include_str!("totals.sql"),
            ])
            .stderr(Stdio::inherit())
            .output()?;
        ensure!(result.status.success(), "未能读取本轮网关汇总");
        Ok(serde_json::from_slice(&result.stdout)?)
    }
}
