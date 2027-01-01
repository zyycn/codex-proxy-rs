//! 基准自带的 HTTP 与模型请求透传进程，打包和处理请求使用同一份作者清单

mod telemetry;

use std::{env, future::pending, path::Path, time::Duration};

use anyhow::{Context, Result};
use gateway_plugin_sdk::{
    CallBudgets, Capability, MANIFEST_VERSION, Stage,
    client::{HttpCall, PluginBuilder, PluginSession, RequestCall, SessionConfig},
};
use serde_json::{Value, json};
use telemetry::{Counters, Meter};

fn author(name: &str) -> Value {
    let version = Capability::Middleware.contract_versions()[0];
    let middleware = if name.starts_with("trace-") {
        json!({"version":version,"stages":["request"],"inputFormats":["openai"],
            "outputFormats":["openai"],"omitBodyAt":["request"]})
    } else {
        let path = if name == "miss" {
            "/unused"
        } else {
            "/v1/responses"
        };
        json!({"version":version,"stages":["http"],"inputFormats":["http"],
            "outputFormats":["http"],"httpPaths":[path]})
    };
    json!({
        "manifestVersion":MANIFEST_VERSION, "publisher":"bench", "name":name,
        "displayName":format!("Benchmark {name}"), "version":"1.0.0",
        "description":"HTTP middleware benchmark", "license":"Apache-2.0",
        "engines":{"codex-proxy-rs":">=3.72.0-0, <4.0.0"},
        "runtime":"trustedProcess","main":"bin/middleware",
        "contributes":{"middleware":middleware},
        "configurationSchema":{"type":"object","properties":{
            "directory":{"type":"string"},"hang":{"type":"boolean"},"epoch":{"type":"integer"}
        },"required":["directory"],"additionalProperties":false}
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    if let Some(name) = env::args().nth(1) {
        // 仅打包阶段有参数，宿主启动后 stdout 专供 SDK
        println!("{}", author(&name));
        return Ok(());
    }
    let counters = Counters::default();
    let mut session = PluginSession::accept(
        Meter(tokio::io::stdin(), counters.clone()),
        Meter(tokio::io::stdout(), counters.clone()),
        SessionConfig::default(),
    )
    .await?;
    let handshake = session.handshake();
    let config = &handshake.configuration;
    let directory = Path::new(config["directory"].as_str().context("缺少采样目录")?);
    let file = directory.join(format!("{}.json", handshake.incarnation));
    let name = handshake
        .plugin_id
        .strip_prefix("bench.")
        .context("插件身份无效")?;
    let hang = config["hang"] == true;
    let calls = counters.clone();
    let builder = PluginBuilder::from_json(&serde_json::to_vec(&author(name))?)?;
    let plugin = if name.starts_with("trace-") {
        builder.middleware(move |call: RequestCall| {
            calls
                .enter()
                .run(async move { call.next.run(call.request).await })
        })?
    } else {
        builder.middleware(move |call: HttpCall| {
            calls.enter().run(async move {
                if hang {
                    return pending().await;
                }
                call.next.run(call.request).await
            })
        })?
    }
    .build()?;
    if hang {
        session.set_call_budgets(CallBudgets::from([(Stage::Http, 100)]))?;
    }
    let running = session.run(plugin);
    tokio::pin!(running);
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    loop {
        tokio::select! {
            result = &mut running => {
                counters.save(&file)?;
                return Ok(result?);
            }
            _ = tick.tick() => counters.save(&file)?,
        }
    }
}
