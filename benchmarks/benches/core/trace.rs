//! 分开测量十次合成调用的记录、决定、流终态和最终快照，不含 RPC 与数据库

use gateway_core::diagnostics::TraceContext;
use serde::Serialize;

use super::Measure;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Call<'a> {
    span_id: &'a str,
    plugin_id: &'a str,
    instance_id: &'a str,
    version: &'a str,
    generation: u64,
    stage: &'a str,
    outcome: &'a str,
    duration_us: u64,
    queue_us: u64,
    callbacks: u64,
    callback_us: u64,
    next_us: u64,
    request_bytes: usize,
    response_bytes: usize,
}

#[derive(Serialize)]
struct Decision {
    decision: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Stream {
    outcome: &'static str,
    duration_us: u64,
    response_bytes: usize,
}

pub(super) fn measure(bench: &mut impl Measure) {
    // 固定输入在计时外生成，避免把插件自身的执行时间混入采集成本
    let ids = [(); 10].map(|()| uuid::Uuid::new_v4().to_string());
    let record = |trace: TraceContext, decision: bool, stream: bool| {
        for id in &ids {
            let Some(span) = trace.record_span(
                "plugin.call",
                &Call {
                    span_id: id,
                    plugin_id: "bench.middleware",
                    instance_id: "bench.instance",
                    version: "1.0.0",
                    generation: 1,
                    stage: "request",
                    outcome: "streaming",
                    duration_us: 3500,
                    queue_us: 5,
                    callbacks: 1,
                    callback_us: 3400,
                    next_us: 3300,
                    request_bytes: 0,
                    response_bytes: 0,
                },
            ) else {
                continue;
            };
            if decision {
                span.record(
                    "plugin.decision",
                    &Decision {
                        decision: "pass_through",
                    },
                );
            }
            if stream {
                span.record(
                    "plugin.stream",
                    &Stream {
                        outcome: "ok",
                        duration_us: 2140,
                        response_bytes: 1024,
                    },
                );
            }
        }
        trace
    };
    let enabled = || TraceContext::new("bench_trace");
    bench.measure("trace_disabled", 32, || {
        record(TraceContext::default(), true, true)
    });
    bench.measure("trace_calls", 1, || record(enabled(), false, false));
    bench.measure("trace_decisions", 1, || record(enabled(), true, false));
    bench.measure("trace_terminals", 1, || record(enabled(), true, true));
    let complete = record(enabled(), true, true);
    let snapshot = complete.snapshot().unwrap();
    assert_eq!(snapshot["totalEvents"], 30);
    assert_eq!(snapshot["events"].as_array().unwrap().len(), ids.len());
    assert_eq!(snapshot["droppedEvents"], 0);
    bench.measure("trace_encode", 1, || complete.snapshot_json().unwrap());
    bench.measure("trace_snapshot", 1, || {
        record(enabled(), true, true).snapshot_json().unwrap()
    });
}
