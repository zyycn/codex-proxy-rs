//! 在同一线程上测量 Core 公开执行路径的耗时分位数与单次分配量。

mod execution;
mod ports;
mod pricing;
mod snapshot;
mod trace;

use std::{env, hint::black_box, sync::Arc, time::Instant};

use clap::Parser;
use criterion::{BenchmarkGroup, Criterion, measurement::WallTime};
use futures::executor::block_on;
use gateway_core::{
    account::{AccountEligibilityPolicy, AccountSelectionContext, AccountSelector},
    routing::{PublicModelId, RoutingContext},
    runtime::RuntimeSnapshotHandle,
};
use serde::Serialize;

use snapshot::{Dataset, SIZES};

#[derive(Parser)]
struct QuickArgs {
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100_000))]
    iterations: u32,
    #[arg(long)]
    size: String,
}

#[derive(Serialize)]
struct Measurement {
    scenario: &'static str,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    bytes_per_op: u64,
    allocations_per_op: u64,
}

struct Quick {
    iterations: usize,
    results: Vec<Measurement>,
}

trait Measure {
    fn measure<T>(&mut self, scenario: &'static str, batch: u32, operation: impl FnMut() -> T);
}

impl Measure for BenchmarkGroup<'_, WallTime> {
    fn measure<T>(&mut self, scenario: &'static str, _: u32, mut operation: impl FnMut() -> T) {
        self.bench_function(scenario, |b| b.iter(&mut operation));
    }
}

impl Measure for Quick {
    fn measure<T>(&mut self, scenario: &'static str, batch: u32, mut operation: impl FnMut() -> T) {
        // 短路径批量计时，避免计时器分辨率盖过单次读取或金额换算。
        let mut run = || {
            for _ in 0..batch {
                black_box(operation());
            }
        };
        run();
        let mut samples = Vec::with_capacity(self.iterations);
        for _ in 0..self.iterations {
            let start = Instant::now();
            run();
            samples.push(start.elapsed().as_secs_f64() * 1000.0 / f64::from(batch));
        }
        samples.sort_unstable_by(f64::total_cmp);
        let percentile = |p: usize| samples[(p * samples.len()).div_ceil(100) - 1];

        // 分配计数只覆盖已预热的工作负载，排除采样、排序及 JSON 编码。
        let allocations = allocation_counter::measure(run);
        self.results.push(Measurement {
            scenario,
            p50_ms: percentile(50),
            p95_ms: percentile(95),
            p99_ms: percentile(99),
            bytes_per_op: allocations.bytes_total / u64::from(batch),
            allocations_per_op: allocations.count_total / u64::from(batch),
        });
    }
}

fn run(bench: &mut impl Measure, data: Dataset) {
    let dataset = data.build();
    let snapshots = RuntimeSnapshotHandle::new(block_on(dataset.compiler.compile()).unwrap());
    let memory = Arc::new(ports::Memory::default());
    let service = execution::service(snapshots.clone(), dataset.providers, &memory);
    let snapshot = snapshots.acquire().unwrap();
    let client = block_on(execution::authenticate(&service));
    let scope = client.catalog_scope();
    let alias = PublicModelId::new(snapshot::ALIAS).unwrap();
    let native = PublicModelId::new(snapshot::NATIVE_MODEL).unwrap();
    let operation = execution::operation();
    let context = RoutingContext::default();
    let plan = || {
        snapshot
            .plan(&native, &operation, scope.clone(), &context)
            .unwrap()
    };
    let routing = plan();
    let mut selection = AccountSelectionContext::new(
        routing.account_selection_policy(),
        AccountEligibilityPolicy::Enforce,
    );
    selection.account_scope = Some(routing.candidates()[0].account_scope().clone());
    let accounts = &dataset.accounts;
    let execute = || block_on(execution::execute(&service, operation.clone()));
    execute();
    memory.verify();
    trace::measure(bench);
    bench.measure("key_authentication", 1, || {
        block_on(execution::authenticate(&service))
    });
    bench.measure("model_resolution", 32, || {
        // 注册表一次完成别名与平台绑定；先取上游短名会丢掉所属平台。
        snapshot
            .registry()
            .resolve_model(&dataset.platform, black_box(&alias))
            .unwrap()
    });
    bench.measure("provider_routing", 1, plan);
    bench.measure("account_selection", 1, || {
        AccountSelector.select(accounts, &selection).unwrap()
    });
    bench.measure("account_wait_order", 1, || {
        AccountSelector.wait_candidates(accounts, &selection)
    });
    bench.measure("snapshot_read", 128, || snapshots.acquire().unwrap());
    bench.measure("snapshot_rebuild", 1, || {
        block_on(dataset.compiler.compile()).unwrap()
    });
    bench.measure("provider_quote", 256, pricing::reported);
    let usage = pricing::usage();
    bench.measure("token_pricing", 64, || {
        pricing::calculated(black_box(&usage))
    });
    bench.measure("core_execution", 1, execute);
    memory.verify();
    trace::measure(bench);
}

fn main() -> Result<(), &'static str> {
    // Cargo 会在 test --all-targets 中不带参数运行 harness=false 的程序。
    if env::args().len() == 1 {
        return Ok(());
    }
    if env::args().any(|arg| matches!(arg.split('=').next(), Some("--iterations" | "--size"))) {
        let args = QuickArgs::parse_from(env::args().filter(|arg| arg != "--bench"));
        let size = SIZES
            .into_iter()
            .find(|size| size.name == args.size)
            .ok_or("请选择 small、medium、large 或 extreme")?;
        let mut quick = Quick {
            iterations: args.iterations as usize,
            results: Vec::new(),
        };
        run(&mut quick, size);
        println!("{}", serde_json::json!({ "results": quick.results }));
    } else {
        let mut criterion = Criterion::default().configure_from_args();
        for size in SIZES {
            let mut group = criterion.benchmark_group(format!("core/{}", size.name));
            run(&mut group, size);
        }
        criterion.final_summary();
    }
    Ok(())
}
