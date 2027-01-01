//! 校验批次、请求序号和账号切换，统一记录 HTTP 与 WebSocket 请求的终态

use std::sync::{Arc, Mutex, MutexGuard};

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Args, Plan};

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Stats {
    pub run: String,
    pub requests: u64,
    pub http: u64,
    pub ws: u64,
    pub plugin_http: u64,
    pub plugin_ws: u64,
    pub ws_connections: u64,
    pub completed: u64,
    pub aborted: u64,
    pub active: u64,
    pub peak_active: u64,
    pub replays: u64,
    pub switches: u64,
    pub invalid: u64,
    pub errors: u64,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Account {
    A,
    B,
}

struct Batch {
    stats: Stats,
    seen: Vec<(u64, Option<Account>)>,
}

impl Batch {
    fn new() -> Self {
        Self {
            stats: Stats {
                run: Uuid::new_v4().simple().to_string(),
                ..Default::default()
            },
            seen: vec![(0, None); 65536],
        }
    }
}

pub(super) struct Upstream {
    pub(super) config: Args,
    pub(super) text: String,
    batch: Mutex<Batch>,
}

impl Upstream {
    pub(super) fn new(config: Args) -> Self {
        Self {
            text: "x".repeat(config.bytes),
            config,
            batch: Mutex::new(Batch::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Batch> {
        self.batch
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub(super) fn start(&self) -> Result<Plan, StatusCode> {
        let mut batch = self.lock();
        if batch.stats.active != 0 {
            return Err(StatusCode::CONFLICT);
        }
        *batch = Batch::new();
        Ok(Plan {
            config: self.config.clone(),
            run: batch.stats.run.clone(),
        })
    }

    pub(super) fn stats(&self) -> Value {
        json!(&self.lock().stats)
    }

    pub(super) fn record_error(&self) {
        self.lock().stats.errors += 1;
    }
}

// Responses 文本输入可原样到达，或经网关规范化为一条用户消息
fn input_id(input: &Value) -> Option<&str> {
    input.as_str().or_else(|| {
        let [message] = input.as_array()?.as_slice() else {
            return None;
        };
        let [part] = message["content"].as_array()?.as_slice() else {
            return None;
        };
        if message["type"] == "message" && message["role"] == "user" && part["type"] == "input_text"
        {
            part["text"].as_str()
        } else {
            None
        }
    })
}

// HTTP 流被丢弃、写端报错和 WS 提前关闭均从同一个守卫归还在途计数
pub(super) struct Turn {
    pub(super) state: Arc<Upstream>,
    pub(super) id: String,
    pub(super) model: String,
    pub(super) completed: bool,
    pub(super) reject: bool,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut batch = self.state.lock();
        batch.stats.active -= 1;
        if self.completed {
            batch.stats.completed += 1;
        } else {
            batch.stats.aborted += 1;
        }
    }
}

impl Turn {
    pub(super) fn begin(
        state: &Arc<Upstream>,
        body: &Value,
        plugin: bool,
        ws_run: Option<&mut String>,
        account: Option<Account>,
    ) -> Result<Self, StatusCode> {
        let request = if plugin { &body["request"] } else { body };
        let expected = if plugin {
            "chat-v2"
        } else {
            &state.config.model
        };
        let input = input_id(&request["input"]).unwrap_or_default();
        let id = if state.config.large_input {
            if input.len() == super::LARGE_INPUT {
                input.trim_end_matches('x')
            } else {
                ""
            }
        } else {
            input
        };
        let mut batch = state.lock();
        let Batch { stats, seen } = &mut *batch;
        stats.requests += 1;
        if let Some(previous) = ws_run {
            stats.ws += 1;
            stats.plugin_ws += u64::from(plugin);
            if *previous != stats.run {
                previous.clone_from(&stats.run);
                stats.ws_connections += 1;
            }
            if !plugin && request["type"] != "response.create" {
                stats.invalid += 1;
                return Err(StatusCode::BAD_REQUEST);
            }
        } else {
            stats.http += 1;
            stats.plugin_http += u64::from(plugin);
        }
        let serial = id
            .strip_prefix(&stats.run)
            .and_then(|s| s.strip_prefix('_'))
            .and_then(|s| s.parse::<u64>().ok());
        let Some(serial) = serial.filter(|n| *n > 0 && body["model"] == expected) else {
            stats.invalid += 1;
            return Err(StatusCode::BAD_REQUEST);
        };
        // 迟到超过一整圈时无法判断重放，归为无效批次，长测不保留全部请求 ID
        let slot = serial as usize % seen.len();
        let (previous, first) = &mut seen[slot];
        let reject = serial > *previous && account.is_some();
        match serial.cmp(previous) {
            std::cmp::Ordering::Less => stats.invalid += 1,
            std::cmp::Ordering::Greater => (*previous, *first) = (serial, account),
            // 只有明确拒绝后的首次异账号重试可以再次使用该 ID
            std::cmp::Ordering::Equal
                if first.is_some() && account.is_some() && *first != account =>
            {
                *first = None;
                stats.switches += 1;
            }
            std::cmp::Ordering::Equal => stats.replays += 1,
        }
        stats.active += 1;
        stats.peak_active = stats.peak_active.max(stats.active);
        Ok(Self {
            state: state.clone(),
            id: id.to_owned(),
            model: expected.to_owned(),
            completed: false,
            reject,
        })
    }
}
