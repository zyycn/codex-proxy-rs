//! 在单一已预热会话上测量各档负载，正确性不满足时不输出成绩

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, future::try_join_all, stream};
use gateway_plugin_runtime::RpcSession;
use gateway_plugin_sdk::{
    Stage,
    call::middleware::{
        AccountRelation, HANDLE_METHOD, MiddlewareMount, MiddlewareRequestHead,
        MiddlewareResponseHead, MiddlewareTransport,
    },
};
use serde_json::{Value, json};

use super::{
    Args, FRAME_SIZE, FRAMES, MIB,
    telemetry::{Observations, percentile},
};

type Session = Arc<RpcSession>;
const TIMEOUT: Duration = Duration::from_secs(30);
const FLOWS: usize = 100;

pub(super) async fn run(
    session: &Session,
    args: Args,
    observations: &mut Observations,
    expected_chunk_bytes: usize,
) -> Result<Value> {
    let call_chunk_bytes = session.call_chunk_bytes();
    ensure!(
        call_chunk_bytes == expected_chunk_bytes,
        "Call 协商分片为 {call_chunk_bytes} 字节，期望 {expected_chunk_bytes} 字节"
    );
    let pid = probe(session, 0).await?;
    let iterations = args.iterations as usize;
    let concurrency = args.concurrency as usize;
    let mut results = Vec::new();
    let small = Bytes::from_static(&[b'x'; 1024]);
    let medium = Bytes::from(vec![b'x'; 8 * MIB]);
    let large = Bytes::from(vec![b'x'; 32 * MIB]);
    let mut baseline = 0.0;
    for (name, label, body, count) in [
        ("small", "1 KiB", &small, iterations * 100),
        (
            "large",
            "1 MiB",
            &Bytes::from(vec![b'x'; MIB]),
            iterations * concurrency,
        ),
        ("large", "8 MiB", &medium, iterations * concurrency),
        ("large", "32 MiB", &large, iterations * concurrency),
        (
            "mixed_small",
            "90% 1 KiB + 10% 8 MiB",
            &small,
            iterations * 100,
        ),
        ("full_body", "8 MiB", &medium, iterations * concurrency),
        (
            "omitted_body",
            "8 MiB",
            &Bytes::new(),
            iterations * concurrency,
        ),
    ] {
        let middleware = matches!(name, "full_body" | "omitted_body");
        let mixed = name == "mixed_small";
        for _ in 0..concurrency {
            request(session, body, middleware).await?;
        }
        observations.reset();
        let batch = stream::iter(0..count)
            .map(|i| {
                let background = mixed && i % 10 == 0;
                let data = if background { &medium } else { body };
                async move {
                    let start = Instant::now();
                    request(session, data, middleware).await?;
                    Ok::<_, anyhow::Error>((background, ms(start)))
                }
            })
            .buffer_unordered(concurrency)
            .try_collect::<Vec<_>>();
        let start = Instant::now();
        let mut rss = super::telemetry::Memory::default();
        let timings = tokio::select! {
            samples=batch => samples?,
            ()=rss.sample(pid), if name=="large" => unreachable!()
        };
        let elapsed = start.elapsed().as_secs_f64();
        let samples = timings
            .into_iter()
            .filter_map(|(background, t)| (!background).then_some(t))
            .collect::<Vec<_>>();
        let n = samples.len();
        let mut row = observations.collect(n, mixed)?;
        let p99 = stats(&mut row, name, label, samples);
        row["rps"] = json!(n as f64 / elapsed);
        if name == "large" {
            rss.snapshot(pid).await;
            row["mib_per_s"] = json!(count as f64 * (body.len() / MIB) as f64 / elapsed);
            row["memory"] = json!(rss);
        }
        if name == "small" {
            baseline = p99;
        }
        if mixed {
            row["background_requests"] = json!(count - n);
            row["p99_ratio"] = json!(p99 / baseline);
        }
        results.push(row);
    }
    results.push(cancel(session, observations, &large, iterations).await?);
    results.push(flows(session, observations, &large, iterations).await?);
    ensure!(probe(session, 0).await? == pid, "SDK 工作进程已更换");
    Ok(json!({
        "iterations": iterations,
        "concurrency": concurrency,
        "call_chunk_bytes": call_chunk_bytes,
        "results": results
    }))
}

fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn stats(row: &mut Value, name: &str, label: &str, mut samples: Vec<f64>) -> f64 {
    samples.sort_unstable_by(f64::total_cmp);
    row["scenario"] = json!(name);
    row["dataset"] = json!(label);
    row["samples"] = json!(samples.len());
    row["p50_ms"] = json!(percentile(&samples, 50));
    row["p95_ms"] = json!(percentile(&samples, 95));
    let p99 = percentile(&samples, 99);
    row["p99_ms"] = json!(p99);
    p99
}

async fn probe(session: &Session, streams: usize) -> Result<u32> {
    let response = session
        .call(
            "probe",
            session.context(Stage::Request, TIMEOUT),
            json!({}),
            Bytes::new(),
        )
        .await?;
    ensure!(
        response.result["streams"] == streams,
        "实际存活流数 {} 与预期 {streams} 不符",
        response.result["streams"]
    );
    Ok(serde_json::from_value(response.result["pid"].clone())?)
}

async fn request(session: &Session, body: &Bytes, middleware: bool) -> Result<()> {
    let mut context = session.context(Stage::Request, TIMEOUT);
    if !middleware {
        let response = session
            .call("receive", context, json!({}), body.clone())
            .await?;
        ensure!(
            response.result == body.len() && response.payload.is_empty(),
            "实收正文长度不匹配"
        );
        return Ok(());
    }
    let request_id = context.resource_scope_id.clone();
    context.request_id = Some(request_id.clone());
    let head = MiddlewareRequestHead {
        body_omitted: body.is_empty(),
        settings_sources: json!({}),
        settings: Value::Null,
        request_id,
        client_key_id: "bench".into(),
        account_group_ids: Vec::new(),
        mount: MiddlewareMount::Request,
        attempt_index: None,
        operation: "generate".into(),
        protocol: "openai".into(),
        endpoint: "/v1/responses".into(),
        transport: MiddlewareTransport::HttpJson,
        provider: None,
        model: None,
        account_id: None,
        account_relation: AccountRelation::Unknown,
        headers: Vec::new(),
    };
    let mut stream = session
        .call_stream(
            HANDLE_METHOD,
            context,
            serde_json::to_value(head)?,
            body.clone(),
        )
        .await?;
    let response: MiddlewareResponseHead = serde_json::from_value(stream.initial.result.take())?;
    ensure!(
        response.response.as_deref() == Some("bench")
            && stream.initial.payload.is_empty()
            && stream.next().await?.is_none(),
        "中间件未原样转交 next 响应"
    );
    Ok(())
}

async fn cancel(
    session: &Session,
    observations: &mut Observations,
    large: &Bytes,
    iterations: usize,
) -> Result<Value> {
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let mut parked = session
            .call_stream(
                "park",
                session.context(Stage::Request, TIMEOUT),
                json!({}),
                Bytes::new(),
            )
            .await?;
        let send = request(session, large, false);
        tokio::pin!(send);
        tokio::select! {
            biased;
            result = &mut send => {
                result?;
                anyhow::bail!("大请求在取消标记之前结束")
            }
            marker = parked.next() => ensure!(marker?.as_deref() == Some(&[1][..]), "缺少在途传输标记")
        }
        drop(parked);
        let ((), elapsed) = tokio::try_join!(send, observations.cancellation_ms())?;
        samples.push(elapsed);
        probe(session, 0).await?;
        observations.reset();
    }
    let mut row = json!({"acknowledged":samples.len()});
    stats(&mut row, "cancel_ack", "32 MiB", samples);
    Ok(row)
}

async fn flows(
    session: &Session,
    observations: &mut Observations,
    large: &Bytes,
    iterations: usize,
) -> Result<Value> {
    let mut first = Vec::with_capacity(iterations * FLOWS);
    let mut complete = Vec::with_capacity(iterations * FLOWS);
    for _ in 0..iterations {
        let streams = try_join_all((0..FLOWS).map(|_| async {
            let start = Instant::now();
            let stream = session
                .call_stream(
                    "flow",
                    session.context(Stage::Request, TIMEOUT),
                    json!({}),
                    Bytes::new(),
                )
                .await?;
            Ok::<_, anyhow::Error>((start, stream))
        }))
        .await?;
        probe(session, FLOWS).await?;
        let responses = try_join_all(streams.into_iter().map(|(start, mut stream)| async move {
            let mut first = 0.0;
            for sequence in 1..=FRAMES {
                let frame = stream.next().await?.context("响应流提前结束")?;
                if sequence == 1 {
                    first = ms(start);
                }
                ensure!(
                    frame.len() == FRAME_SIZE
                        && frame.first() == Some(&sequence)
                        && frame.last() == Some(&sequence),
                    "流事件乱序或大小不符"
                );
            }
            ensure!(stream.next().await?.is_none(), "收到额外流事件");
            Ok::<_, anyhow::Error>((first, ms(start)))
        }));
        let (values, ()) = tokio::try_join!(responses, request(session, large, false))?;
        probe(session, 0).await?;
        observations.reset();
        for (ttft, total) in values {
            first.push(ttft);
            complete.push(total);
        }
    }
    first.sort_unstable_by(f64::total_cmp);
    let mut row = json!({"first_frame_p50_ms":percentile(&first,50),"first_frame_p95_ms":percentile(&first,95),"first_frame_p99_ms":percentile(&first,99),"active_streams":FLOWS,"remaining_streams":0});
    stats(&mut row, "streams", "100 流 + 32 MiB", complete);
    Ok(row)
}
