//! 每轮新建本机服务和一次性凭据，不读取使用者的部署配置。

mod admin;
mod container;

use admin::Admin;
pub(crate) use container::Container;

use std::{
    env, fs,
    net::TcpListener,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use reqwest::Client;
use serde_json::{Value, json};

use tempfile::TempDir;
use tokio::{
    process::Child,
    time::{sleep, timeout},
};
use uuid::Uuid;

fn secret() -> String {
    Uuid::new_v4().simple().to_string()
}

pub(crate) struct Gateway {
    child: Child,
    _work: TempDir,
    _redis: Container,
    pg: Container,
    pub(crate) url: String,
    pub(crate) key: String,
    pub(crate) cookie: String,
}

impl Gateway {
    pub(crate) async fn start(
        binary: &Path,
        upstream: &str,
        transport: &str,
        plugin: Option<&Path>,
        concurrency: u32,
        retry: bool,
    ) -> Result<Self> {
        let pg = Container::postgres().await?;
        let redis = Container::redis().await?;
        let work = tempfile::tempdir()?;
        let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let url = format!("http://127.0.0.1:{port}");
        let password = secret();
        let config = json!({
            "schema_version":1,
            "host":{"timezone":"UTC","listen":{"host":"127.0.0.1","port":port},
              "runtime_data_dir":"../data","worker_shutdown_timeout_seconds":30,
              "logging":{"level":"warn","stdout":true,
              "file":{"enabled":false,"directory":"../logs","retention_days":1,"max_file_size_mb":20}}},
            "store":{"database":{"url": format!("postgres://postgres@{}/postgres",pg.address),"password":pg.password},
                     "redis":{"url":format!("redis://{}/",redis.address),"password":redis.password}},
            "admin":{"default_username":"admin@cpr.local","default_password":password,
                     "session_ttl_minutes":1440,"session_absolute_ttl_minutes":2880},
            "client":{"session_ttl_minutes":1440},
            "api":{"asset_directory":"../assets","cors_allowed_origins":[],"request_id_header":"x-request-id"}
        });
        fs::create_dir(work.path().join("deploy"))?;
        fs::create_dir(work.path().join("assets"))?;
        fs::write(
            work.path().join("deploy/config.yaml"),
            serde_json::to_vec(&config)?,
        )?;
        let mut command = tokio::process::Command::new(binary);
        for (name, _) in env::vars_os() {
            let key = name.to_string_lossy().to_ascii_uppercase();
            if key.starts_with("CPR_") || key.ends_with("_PROXY") {
                command.env_remove(name);
            }
        }
        let mut child = command
            .current_dir(work.path())
            .kill_on_drop(true)
            .stdout(fs::File::create(work.path().join("gateway.log"))?)
            .stderr(Stdio::null())
            .spawn()?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()?;
        timeout(Duration::from_secs(30), async {
            loop {
                ensure!(child.try_wait()?.is_none(), "网关就绪前退出");
                if client
                    .get(format!("{url}/readyz"))
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
                {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .context("网关启动超时")??;
        let admin = Admin::login(client, &url, &password).await?;
        let key = admin
            .configure(upstream, transport, plugin, concurrency, retry)
            .await?;
        Ok(Self {
            child,
            _work: work,
            _redis: redis,
            pg,
            cookie: admin.cookie,
            url,
            key,
        })
    }

    pub(crate) fn pid(&self) -> Result<u32> {
        self.child.id().context("网关已退出")
    }

    pub(crate) async fn finish(mut self) -> Result<Value> {
        ensure!(self.child.try_wait()?.is_none(), "网关异常退出");
        let signalled = Command::new("kill")
            .arg("-TERM")
            .arg(self.pid()?.to_string())
            .status()?;
        ensure!(signalled.success(), "无法通知网关排空");
        let status = timeout(Duration::from_secs(45), self.child.wait())
            .await
            .context("网关排空超时")??;
        ensure!(status.success(), "网关退出异常 {status}");
        self.pg.totals()
    }
}
