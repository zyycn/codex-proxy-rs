//! 通过宿主管理 API 创建测试账号、临时 Key 和可选的样例实例。

use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use reqwest::{
    Client, RequestBuilder,
    header::{COOKIE, ORIGIN, SET_COOKIE},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::secret;

pub(crate) struct Admin {
    client: Client,
    url: String,
    pub(crate) cookie: String,
}

impl Admin {
    pub(super) async fn login(client: Client, url: &str, password: &str) -> Result<Self> {
        let login = client
            .post(format!("{url}/api/auth/login"))
            .header(ORIGIN, url)
            .json(&json!({"mode":"admin","password":password}))
            .send()
            .await?
            .error_for_status()?;
        let cookie = login
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok()?.split(';').next())
            .collect::<Vec<_>>()
            .join("; ");
        ensure!(!cookie.is_empty(), "测试会话未创建");
        Ok(Self {
            client,
            url: url.to_owned(),
            cookie,
        })
    }

    fn post(&self, path: &str) -> RequestBuilder {
        self.client.post(format!("{}/api/admin/{path}", self.url))
    }

    async fn data(&self, request: RequestBuilder) -> Result<Value> {
        let mut value = self.response(request).await?;
        ensure!(value.get("data").is_some(), "管理接口缺少 data");
        Ok(value["data"].take())
    }

    async fn response(&self, request: RequestBuilder) -> Result<Value> {
        let reply = request
            .header(ORIGIN, &self.url)
            .header(COOKIE, &self.cookie)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?;
        Ok(reply)
    }

    pub(super) async fn configure(
        &self,
        upstream: &str,
        transport: &str,
        plugin: Option<&Path>,
        concurrency: u32,
        retry: bool,
    ) -> Result<String> {
        let mut groups = vec![];
        if plugin.is_some() {
            let group = self
                .data(self.post("account-groups/create").json(&json!({
                    "name":"Benchmark","description":"local","color":"#123456FF"
                })))
                .await?;
            groups.push(group["id"].as_str().context("测试分组未创建")?.to_owned());
        }
        // 每个账号各有固定路径，模拟上游据此检查换号，不读取鉴权信息。
        let accounts: &[&str] = if retry { &["/a", "/b"] } else { &[""] };
        for path in accounts {
            self.data(self.post("accounts/import").json(&json!({
            "provider":"openai",
            "data":{"authentication_kind":"api_key","name":format!("Loopback{path}"),"base_url":format!("{upstream}{path}/v1"),
                    "api_key":format!("sk-{}",secret()),"protocol":"responses","transport":transport},
            "settings":{"enabled":true,"concurrencyLimit":concurrency,"weight":1,"rpmLimit":0,"groupIds":groups}
        }))).await?;
        }
        if let Some(package) = plugin {
            self.plugin(package, upstream, &groups).await?;
        }
        let key = self
            .data(self.post("client-keys/create").json(&json!({
                "name":"Benchmark","groupIds":groups,"maxConcurrency":0,"requestsPerMinute":0
            })))
            .await?;
        Ok(key["plaintextKey"]
            .as_str()
            .context("测试 Key 未创建")?
            .to_owned())
    }

    pub(crate) async fn instances(&self) -> Result<Vec<Value>> {
        let list = self
            .data(
                self.client
                    .get(format!("{}/api/admin/plugins/instances", self.url)),
            )
            .await?;
        Ok(serde_json::from_value(list)?)
    }

    pub(crate) async fn update(
        &self,
        instance: &Value,
        configuration: Value,
        order: usize,
        stage: &str,
    ) -> Result<()> {
        let mut bindings = instance["bindings"].clone();
        ensure!(bindings[0]["stage"] == stage, "缺少默认 {stage} 绑定");
        bindings[0]["order"] = json!(order);
        self.data(self.post("plugins/instances/update").json(&json!({
            "id":instance["id"],"instance":{
                "name":instance["name"],"artifactSha256":instance["artifactSha256"],
                "expectedRevision":instance["revision"],"configuration":configuration,
                "enabled":true,"bindings":bindings
            }
        })))
        .await?;
        Ok(())
    }

    pub(crate) async fn upload(&self, path: &Path) -> Result<String> {
        let package = fs::read(path)?;
        use std::fmt::Write;
        let mut hash = String::with_capacity(64);
        for byte in Sha256::digest(&package) {
            write!(hash, "{byte:02x}")?;
        }
        self.data(
            self.post(&format!("plugins/artifacts/upload?sha256={hash}"))
                .header("content-type", "application/octet-stream")
                .body(package),
        )
        .await?;
        Ok(hash)
    }

    async fn plugin(&self, path: &Path, upstream: &str, groups: &[String]) -> Result<()> {
        let hash = self.upload(path).await?;
        let instance = self
            .data(self.post("plugins/instances").json(&json!({
                "name":"Loopback","enabled":true,"artifactSha256":hash,"bindings":[],
                "configuration":{"provider_id":"p-bench","base_url":upstream,"transport":"http"}
            })))
            .await?;
        let id = instance["id"].as_str().context("样例实例未创建")?;
        let revision = instance["configRevision"]
            .as_u64()
            .context("样例缺少版本")?;
        let prefix = format!("plugins/extensions/{id}/{hash}/{revision}/api");
        self.response(
            self.post(&format!("{prefix}/accounts/create"))
                .json(&json!({
                    "resourceKey":"bench","name":"Test","apiKey":secret()
                })),
        )
        .await?;
        let overview = self
            .response(
                self.client
                    .get(format!("{}/api/admin/{prefix}/overview", self.url)),
            )
            .await?;
        let account = &overview["accounts"][0];
        ensure!(
            account["id"].is_string() && account["revision"].is_number(),
            "未读取到样例账号及版本"
        );
        self.response(self.post(&format!("{prefix}/groups/change")).json(&json!({
            "id":account["id"],"revision":account["revision"],"groupIds":groups
        })))
        .await?;
        Ok(())
    }
}
