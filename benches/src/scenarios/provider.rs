//! 样例 Provider 的标准模型映射、自定义回显和任务创建下载校验

use std::{convert::Infallible, time::Instant};

use futures::stream;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::Value;

use super::{Check, Target, status};
use crate::metrics::Timing;

impl Target {
    pub(super) fn plugin_model(&self) -> (String, &'static str) {
        (format!("{}/chat", self.provider), "chat-v2")
    }

    pub(super) fn plugin_path(&self) -> String {
        format!("/v1/sample/{}", self.provider)
    }

    fn plugin_url(&self) -> String {
        format!("{}{}", self.gateway, self.plugin_path())
    }

    pub(super) async fn echo(
        &self,
        id: &str,
        sse: bool,
        disconnect: bool,
        start: Instant,
    ) -> Check<Timing> {
        let content_type = if sse {
            "text/event-stream"
        } else {
            "application/octet-stream"
        };
        let parts: Vec<_> = (0..4)
            .map(|i| {
                if sse {
                    format!("data: {id}-{i}\n\n").into_bytes()
                } else {
                    let mut bytes = id.as_bytes().to_vec();
                    bytes.resize(1024, i);
                    bytes
                }
            })
            .collect();
        let first = parts[0].len();
        let expected = parts.concat();
        let stream = stream::iter(parts.into_iter().map(Ok::<_, Infallible>));
        let mut response = self
            .http
            .post(format!("{}/echo", self.plugin_url()))
            .header(AUTHORIZATION, self.auth.clone())
            .header(CONTENT_TYPE, content_type)
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await
            .map_err(|_| "http_send")?;
        status(&response, 202, content_type)?;
        if response
            .headers()
            .get("x-sample-provider")
            .and_then(|v| v.to_str().ok())
            != Some(&self.provider)
        {
            return Err("wrong_provider".into());
        }
        let mut offset = 0;
        let mut timing = Timing::default();
        while let Some(chunk) = response.chunk().await.map_err(|_| "http_read")? {
            if expected.get(offset..offset + chunk.len()) != Some(chunk.as_ref()) {
                return Err("invalid_echo".into());
            }
            offset += chunk.len();
            if sse && timing.frame.is_none() && offset >= first {
                timing.frame = Some(start.elapsed());
                if disconnect {
                    return Err("disconnected".into());
                }
            }
        }
        if offset != expected.len() {
            return Err("incomplete_echo".into());
        }
        Ok(timing)
    }

    pub(super) async fn job(&self, id: &str) -> Check<Timing> {
        let url = format!("{}/jobs", self.plugin_url());
        let response = self
            .http
            .post(&url)
            .header(AUTHORIZATION, self.auth.clone())
            .body(id.to_owned())
            .send()
            .await
            .map_err(|_| "http_send")?;
        status(&response, 201, "application/json")?;
        let value: Value = response.json().await.map_err(|_| "invalid_json")?;
        let task = value["id"].as_str().ok_or("missing_job_id")?;
        if task.is_empty()
            || !task
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || value["provider"] != self.provider
            || value["size"] != id.len()
            || value["status"] != "ready"
        {
            return Err("invalid_job".into());
        }
        let download = self
            .http
            .get(format!("{url}/{task}/content"))
            .header(AUTHORIZATION, self.auth.clone())
            .send()
            .await
            .map_err(|_| "job_read")?;
        if download.status() != 200 || download.bytes().await.map_err(|_| "job_download")? != id {
            return Err("wrong_job_content".into());
        }
        Ok(Timing::default())
    }
}
