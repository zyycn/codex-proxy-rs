//! 按发包序号分配混合流量与故障注入，核对换号及传输约束

use anyhow::{Result, ensure};

use crate::upstream::Stats;

use super::Scenario;

impl Scenario {
    fn choose(self, index: u64, with_plugin: bool) -> Self {
        if self != Self::Mixed {
            return self;
        }
        // 按发包序号交错分配，避免响应速度和并发数改变配比
        if with_plugin {
            return match index % 20 {
                1 | 6 | 11 | 16 => Self::Http,
                3 | 9 | 15 => Self::Ws,
                4 | 14 => Self::PluginGenerate,
                7 | 17 => Self::PluginHttp,
                19 => Self::Admin,
                _ => Self::Sse,
            };
        }
        match index % 15 {
            1 | 5 | 9 | 13 => Self::Http,
            3 | 7 | 11 => Self::Ws,
            _ => Self::Sse,
        }
    }

    pub(crate) fn breakdown(self, with_plugin: bool) -> &'static [Self] {
        if self != Self::Mixed {
            return &[];
        }
        if with_plugin {
            &[
                Self::Http,
                Self::Sse,
                Self::Ws,
                Self::PluginGenerate,
                Self::PluginHttp,
                Self::Admin,
            ]
        } else {
            &[Self::Http, Self::Sse, Self::Ws]
        }
    }

    pub(crate) fn plan(
        self,
        index: u64,
        with_plugin: bool,
        seed: u64,
        cancel_rate: f64,
        disconnect_rate: f64,
    ) -> (Self, bool, bool) {
        let kind = self.choose(index, with_plugin);
        let draw = draw(index, seed);
        let cancel = draw < cancel_rate;
        let disconnect =
            !cancel && draw < cancel_rate + disconnect_rate && kind.supports_disconnect();
        (kind, cancel, disconnect)
    }

    pub(crate) fn validate(
        self,
        with_plugin: bool,
        requests: Option<u64>,
        cancel_rate: f64,
        disconnect_rate: f64,
        expected: Option<&str>,
    ) -> Result<()> {
        ensure!(
            !with_plugin || self == Self::Mixed,
            "--with-plugin 仅用于 mixed"
        );
        ensure!(
            cancel_rate >= 0.0 && disconnect_rate >= 0.0 && cancel_rate + disconnect_rate <= 1.0,
            "取消与断连比例须非负且合计不超过 1"
        );
        ensure!(
            disconnect_rate == 0.0 || self.supports_disconnect(),
            "断连只用于流式场景"
        );
        ensure!(
            expected.is_none() || self.generates(),
            "非生成场景不能指定上游传输"
        );
        if self == Self::Retry {
            ensure!(
                cancel_rate == 0.0 && expected != Some("ws"),
                "换号测量要求 HTTP 上游，不能注入取消"
            );
        }
        if self == Self::PluginJob {
            ensure!(
                requests.is_some_and(|n| n <= 64),
                "样例插件每实例最多保存 64 条任务，请指定 --requests 1 到 64"
            );
        }
        Ok(())
    }

    pub(crate) fn check_upstream(
        self,
        upstream: &Stats,
        totals: (u64, u64, u64),
        with_plugin: bool,
        expected: Option<&str>,
        problems: &mut Vec<&'static str>,
    ) {
        let (requests, ok, disconnected) = totals;
        if upstream.active != 0 {
            problems.push("upstream_busy");
        }
        if upstream.invalid != 0 {
            problems.push("invalid_upstream_request");
        }
        if upstream.replays != 0 {
            problems.push("unexpected_replay");
        }

        if self.generates() {
            if self == Self::Retry {
                if upstream.requests != requests.saturating_mul(2)
                    || upstream.switches != requests
                    || upstream.errors != requests
                    || upstream.completed != requests
                {
                    problems.push("account_switch_mismatch");
                }
            } else if upstream.requests > requests
                || upstream.requests < ok + disconnected
                || upstream.completed < ok
            {
                problems.push("upstream_count_mismatch");
            }
            if let Some(expected) = expected {
                let (http, ws) = if with_plugin {
                    (
                        upstream.http - upstream.plugin_http,
                        upstream.ws - upstream.plugin_ws,
                    )
                } else {
                    (upstream.http, upstream.ws)
                };
                let observed = if expected == "ws" { ws } else { http };
                if observed == 0 || observed != http + ws {
                    problems.push("unexpected_transport");
                }
            }
        } else if upstream.requests != 0 {
            problems.push("unexpected_upstream_request");
        }
    }
}

// 根据发包序号独立抽样，完成顺序和并发数变化不影响同一序号的取消决定
fn draw(index: u64, seed: u64) -> f64 {
    let mut x = seed.wrapping_add(index.wrapping_mul(0x9e3779b97f4a7c15));
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    f64::from(((x ^ (x >> 31)) >> 32) as u32) / 4294967296.0
}
