//! 使用公开 SDK 驱动真实子进程，覆盖受管任务的并发与恢复

use gateway_plugin_sdk::{
    ErrorCode, Frame, PluginFault,
    client::{
        CallFuture, CallReply, PluginCall, PluginHandler, PluginSession, SessionConfig, write_frame,
    },
};
use serde_json::json;
use std::{io::Write as _, path::Path, time::Duration};
use tokio::io::AsyncReadExt as _;

// 只限制握手之后可读的原始字节数，分片、取消和重组全部交给正式 SDK
fn gated_input(mut input: tokio::io::Stdin, directory: &Path) -> tokio::io::DuplexStream {
    let directory = directory.to_owned();
    let (mut writer, reader) = tokio::io::duplex(8192);
    tokio::spawn(async move {
        for (name, bytes) in [
            ("start", 16 * 1024),
            ("middle", 2 * 1024 * 1024),
            ("tail", 1536 * 1024),
        ] {
            let mut portion = (&mut input).take(bytes);
            if tokio::io::copy(&mut portion, &mut writer).await.unwrap() != bytes {
                return;
            }
            std::fs::write(directory.join(name), b"paused").unwrap();
            let release = directory.join(format!("resume-{name}"));
            while !release.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let _ = tokio::io::copy(&mut input, &mut writer).await;
    });
    reader
}

pub(super) async fn run(hello: Frame, input: tokio::io::Stdin) {
    let mut prefix = Vec::new();
    write_frame(&mut prefix, &hello).await.unwrap();
    let input: Box<dyn tokio::io::AsyncRead + Send + Unpin> =
        if let gateway_plugin_sdk::Message::Hello { handshake } = &hello.message
            && let Some(directory) = handshake.configuration["call_gate"].as_str()
        {
            Box::new(gated_input(input, Path::new(directory)))
        } else {
            Box::new(input)
        };
    let input = std::io::Cursor::new(prefix).chain(input);
    let mut config = SessionConfig::default();
    if matches!(&hello.message, gateway_plugin_sdk::Message::Hello { handshake } if handshake.configuration.get("backup_marker").is_some())
    {
        config.maximum_stream_chunk_bytes = 32 * 1024;
    }
    let session = PluginSession::accept(input, tokio::io::stdout(), config)
        .await
        .unwrap();
    let handler = Handler {
        configuration: session.handshake().configuration.clone(),
        contributes: session.handshake().contributes.clone(),
    };
    session.run(handler).await.unwrap();
}

struct Handler {
    configuration: serde_json::Value,
    contributes: gateway_plugin_sdk::Contributions,
}

impl Handler {
    async fn queries(&self, call: &PluginCall, key: &str) -> Vec<serde_json::Value> {
        let mut results = Vec::new();
        for query in self.configuration[key].as_array().unwrap() {
            let metadata = query.get("params").is_some() || query["method"] == "host.keys.list";
            let params = if metadata {
                query.get("params").unwrap_or(&query["query"]).clone()
            } else {
                json!({})
            };
            let payload = if metadata {
                query["body"]
                    .as_str()
                    .map_or_else(Vec::new, |body| body.as_bytes().to_vec())
            } else {
                serde_json::to_vec(&query["query"]).unwrap()
            };
            let result = call
                .host
                .call(query["method"].as_str().unwrap(), params, payload)
                .await;
            results.push(match result {
                Ok(reply) if metadata => {
                    assert!(reply.payload.is_empty());
                    reply.result
                }
                Ok(reply) => {
                    assert_eq!(reply.result, json!({}));
                    serde_json::from_slice(&reply.payload).unwrap()
                }
                Err(error) => json!({"error":error.into_plugin_fault().code}),
            });
        }
        results
    }
}

impl PluginHandler for Handler {
    fn call(&self, call: PluginCall) -> CallFuture<'_> {
        if let Some(directory) = self.configuration["call_gate"].as_str() {
            // 在业务入口同步记录副作用，不能等到返回结果后才判断取消是否漏投
            let mut calls = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(Path::new(directory).join("calls"))
                .unwrap();
            writeln!(calls, "{}", call.context.call_id).unwrap();
        }
        Box::pin(async move {
            match call.method.as_str() {
                "stream_events" => Ok(CallReply::stream(
                    json!({}),
                    Vec::new(),
                    gateway_plugin_sdk::client::ResponseStream::from_chunks(vec![
                        call.payload,
                        b"tail".to_vec(),
                    ]),
                )),
                "plugin.register" => Ok(CallReply::unary(
                    serde_json::to_value(gateway_plugin_sdk::call::registration::Registration {
                        contributes: self.contributes.clone(),
                    })
                    .unwrap(),
                    Vec::new(),
                )),
                "management.register" => Ok(CallReply::unary(
                    json!({}),
                    serde_json::to_vec(&self.configuration["management_registration"]).unwrap(),
                )),
                "frontend_auth.identifier" => Ok(CallReply::unary(
                    json!({"identifier":"fixture-auth"}),
                    Vec::new(),
                )),
                "frontend_auth.authenticate" => {
                    let request: gateway_plugin_sdk::call::frontend_authentication::FrontendAuthenticationRequest = serde_json::from_slice(&call.payload).unwrap();
                    assert_eq!(
                        request.authorization,
                        self.configuration["expected_frontend_authorization"]
                            .as_str()
                            .unwrap()
                    );
                    let facts = if self.configuration.get("auth_queries").is_some() {
                        self.queries(&call, "auth_queries").await
                    } else {
                        Vec::new()
                    };
                    if let Some(path) =
                        self.configuration["frontend_authentication_marker"].as_str()
                    {
                        std::fs::write(path, serde_json::to_vec(&facts).unwrap()).unwrap();
                    }
                    Ok(CallReply::unary(
                        json!({}),
                        serde_json::to_vec(&self.configuration["frontend_authentication_result"])
                            .unwrap(),
                    ))
                }
                "management.handle" if self.configuration["host_domains"] == true => {
                    host_domains(&call).await
                }
                "management.handle" if self.configuration.get("backup_marker").is_some() => {
                    let facts =
                        backup(&call, self.configuration["backup_marker"].as_str().unwrap())
                            .await?;
                    Ok(CallReply::unary(
                        json!({"status":200,"content_type":"application/json"}),
                        serde_json::to_vec(&facts).unwrap(),
                    ))
                }
                "management.handle" => {
                    let results = if let Some(query) = self.configuration.get("adopt_budget_window")
                    {
                        use gateway_plugin_sdk::call::key_budgets::{
                            ExplicitBudgetWindow, GetKeyBudgetWindowRequest,
                            SetKeyBudgetWindowRequest,
                        };
                        let query: GetKeyBudgetWindowRequest =
                            serde_json::from_value(query.clone()).unwrap();
                        let before = call.host.keys().get_budget_window(query.clone()).await?;
                        call.host
                            .keys()
                            .set_budget_window(SetKeyBudgetWindowRequest {
                                client_key_id: query.client_key_id.clone(),
                                period: query.period,
                                expected_revision: before.revision,
                                window: Some(ExplicitBudgetWindow {
                                    starts_at_us: before.starts_at_us.unwrap(),
                                    ends_at_us: before.ends_at_us.unwrap(),
                                }),
                            })
                            .await?;
                        let after = call.host.keys().get_budget_window(query).await?;
                        vec![json!(before), json!(after)]
                    } else {
                        self.queries(&call, "data_queries").await
                    };
                    Ok(CallReply::unary(
                        json!({"status":200,"content_type":"application/json"}),
                        serde_json::to_vec(&results).unwrap(),
                    ))
                }
                "callback" => {
                    let reply = call
                        .host
                        .call(
                            call.params["method"].as_str().unwrap(),
                            json!({}),
                            Vec::new(),
                        )
                        .await
                        .map_err(|error| error.into_plugin_fault())?;
                    Ok(CallReply::unary(reply.result, reply.payload))
                }
                "partial" => {
                    let fast = Box::pin(call.host.call("fast", json!({}), Vec::new()));
                    let slow = Box::pin(call.host.call("slow", json!({}), Vec::new()));
                    let (first, remaining) = match futures::future::select(fast, slow).await {
                        futures::future::Either::Left(pair)
                        | futures::future::Either::Right(pair) => pair,
                    };
                    first.map_err(|error| error.into_plugin_fault())?;
                    call.host
                        .call("processed", json!({}), Vec::new())
                        .await
                        .map_err(|error| error.into_plugin_fault())?;
                    remaining.await.map_err(|error| error.into_plugin_fault())?;
                    Ok(CallReply::unary(json!("complete"), Vec::new()))
                }
                "busy" => {
                    std::fs::write(call.params["marker"].as_str().unwrap(), "entered").unwrap();
                    // 保持一次 poll 未返回，代表确实占用执行名额的工作
                    std::thread::sleep(std::time::Duration::from_millis(
                        call.params["delay_ms"].as_u64().unwrap(),
                    ));
                    Ok(CallReply::unary(json!("busy complete"), Vec::new()))
                }
                "yield" => {
                    for _ in 0..16 {
                        tokio::task::yield_now().await;
                    }
                    Ok(CallReply::unary(json!("yielded"), Vec::new()))
                }
                "drop_callback" => {
                    let mut pending = Box::pin(call.host.call("slow", json!({}), Vec::new()));
                    assert!(futures::poll!(&mut pending).is_pending());
                    drop(pending);
                    Ok(CallReply::unary(json!("dropped"), Vec::new()))
                }
                "echo" => Ok(CallReply::unary(call.params, call.payload)),
                _ => Err(PluginFault::new(
                    ErrorCode::InvalidInput,
                    "unknown fixture method",
                )),
            }
        })
    }
}

async fn backup(call: &PluginCall, marker: &str) -> Result<serde_json::Value, PluginFault> {
    use gateway_plugin_sdk::call::host;
    use sha2::{Digest as _, Sha256};
    if call.params["query"] == "probe" {
        let id = std::fs::read_to_string(marker).unwrap();
        let read = call
            .host
            .call(
                host::BACKUP_STREAM_READ,
                json!({"stream":id, "maximum_bytes":1024}),
                vec![],
            )
            .await
            .err()
            .unwrap()
            .into_plugin_fault();
        let create = call.host.backups().create().await.err().unwrap();
        return Ok(json!([read.code, create.code]));
    }
    let mut first = call.host.backups().create().await?;
    if call.params["query"] == "hold" {
        std::fs::write(marker, &first.metadata().backup_id).unwrap();
        return std::future::pending().await;
    }
    first.close().await?;
    first.close().await?;
    assert!(first.read().await?.is_none());
    let mut archive = call.host.backups().create().await?;
    let mut hash = Sha256::new();
    let mut size = 0_u64;
    let mut chunks = 0;
    while let Some(chunk) = archive.read().await? {
        if chunks == 0 {
            assert!(chunk.starts_with(&[0x1f, 0x8b]));
            assert_eq!(chunk.len(), host::BACKUP_CHUNK_BYTES);
        }
        size += chunk.len() as u64;
        hash.update(chunk);
        chunks += 1;
    }
    archive.close().await?;
    let metadata = archive.metadata();
    assert_eq!(metadata.size_bytes, size);
    assert_eq!(metadata.sha256, hex::encode(hash.finalize()));
    Ok(json!({"backup_id": metadata.backup_id, "file_name": metadata.file_name, "chunks": chunks}))
}

async fn host_domains(call: &PluginCall) -> Result<CallReply, PluginFault> {
    use gateway_plugin_sdk::call::{
        data::AccountFactsQuery, queues::QueueQuery, services::settings,
    };

    let accounts = call
        .host
        .accounts()
        .facts(AccountFactsQuery {
            provider_id: None,
            cursor: None,
            limit: 10,
        })
        .await?;
    let current = call.host.settings().load().await.unwrap();
    let revision = current.config_revision;
    let mut command = settings::ReplaceRuntimeSettings::from(current);
    command.expected_revision = settings::Revision::new(revision.get() + 1).unwrap();
    let mutation = settings::MutationContext {
        actor: settings::MutationActor::System,
        request_id: call.context.request_id.clone().unwrap(),
    };
    let Err(conflict) = call.host.settings().replace((mutation, command)).await else {
        panic!("不应提交版本过期的设置")
    };
    let queues = call
        .host
        .queues()
        .snapshot(QueueQuery {
            account_ids: accounts
                .accounts
                .into_iter()
                .map(|row| row.account_id)
                .collect(),
            client_key_ids: Vec::new(),
        })
        .await?;
    Ok(CallReply::unary(
        json!({"status":200,"content_type":"application/octet-stream"}),
        serde_json::to_vec(&json!({"revision":revision,"conflict":conflict.kind,"queues":queues}))
            .unwrap(),
    ))
}
