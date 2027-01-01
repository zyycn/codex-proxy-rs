//! 对每个场景的多轮中位数做版本对照，单独标注需要复测的指标。

use crate::scenarios::Scenario;
use serde_json::{Value, json};

fn median(mut samples: Vec<f64>) -> f64 {
    samples.sort_unstable_by(f64::total_cmp);
    let n = samples.len();
    (samples[(n - 1) / 2] + samples[n / 2]) / 2.
}

pub(crate) fn changes(rounds: &[Value], scenarios: &[Scenario]) -> Vec<Value> {
    let mut result = Vec::new();
    for (index, scenario) in scenarios.iter().enumerate() {
        for (key, warn, severe) in [
            ("rps", 5., 10.),
            ("p50_ms", 5., 15.),
            ("p95_ms", 5., 15.),
            ("p99_ms", 10., 20.),
            ("first_frame_p95_ms", 5., 15.),
        ] {
            let sample = |name: &str| {
                rounds
                    .iter()
                    .map(|r| r[name]["results"][index][key].as_f64())
                    .collect::<Option<Vec<_>>>()
                    .map(median)
            };
            let (Some(base), Some(head)) = (sample("base"), sample("head")) else {
                continue;
            };
            let delta = (base > 0.).then(|| (head - base) * 100. / base);
            let level = match delta.map(|v| if key == "rps" { -v } else { v }) {
                None => "无基准",
                Some(v) if v >= severe => "重点复测",
                Some(v) if v >= warn => "建议复测",
                _ => "正常",
            };
            result.push(json!({"scenario":scenario,"metric":key,"base":base,"head":head,"delta_percent":delta,"level":level}));
        }
    }
    result
}
