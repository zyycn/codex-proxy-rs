//! 在负载进程外抽样网关资源。缺失值为空，短场景不强求周期采样。

use serde_json::{Value, json};
use std::time::Instant;
use tokio::process::Command;

pub(crate) struct Resources {
    middleware: bool,
    start: Instant,
    samples: Vec<Value>,
}

impl Resources {
    pub(crate) fn new(middleware: bool) -> Self {
        Self {
            middleware,
            start: Instant::now(),
            samples: Vec::new(),
        }
    }

    pub(crate) async fn sample(&mut self, pid: u32) {
        let pid = pid.to_string();
        let rss = Command::new("ps")
            .kill_on_drop(true)
            .args(["-o", "rss=", "-p", &pid])
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok()?.trim().parse::<u64>().ok());
        #[cfg(target_os = "linux")]
        let fds = std::fs::read_dir(format!("/proc/{pid}/fd"))
            .ok()
            .map(Iterator::count);
        #[cfg(not(target_os = "linux"))]
        let fds = Command::new("lsof")
            .kill_on_drop(true)
            .args(["-nP", "-p", &pid, "-Ff"])
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                o.stdout
                    .split(|b| *b == b'\n')
                    .filter(|line| {
                        line.first() == Some(&b'f') && line.get(1).is_some_and(u8::is_ascii_digit)
                    })
                    .count()
            });
        let mut sample =
            json!({"elapsed_s":self.start.elapsed().as_secs_f64(),"rss_kib":rss,"fds":fds});
        if self.middleware {
            sample["plugin_rss_kib"] = json!(plugin_rss(&pid).await);
        }
        self.samples.push(sample);
    }

    pub(crate) fn finish(self) -> Value {
        let peak = |key: &str| self.samples.iter().filter_map(|s| s[key].as_u64()).max();
        let mut result = json!({"peak_rss_kib":peak("rss_kib"),"peak_fds":peak("fds")});
        if self.middleware {
            result["peak_plugin_rss_kib"] = json!(peak("plugin_rss_kib"));
        }
        result["samples"] = Value::Array(self.samples);
        result
    }
}

// 隔离矩阵中只有插件是网关的直接子进程，热更新时并存的进程计入同一采样点
async fn plugin_rss(parent: &str) -> Option<u64> {
    let children = Command::new("pgrep")
        .args(["-P", parent])
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if children.status.code() == Some(1) {
        return Some(0);
    }
    if !children.status.success() {
        return None;
    }
    let ids = std::str::from_utf8(&children.stdout)
        .ok()?
        .trim()
        .replace('\n', ",");
    let sample = Command::new("ps")
        .args(["-o", "rss=", "-p", &ids])
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !sample.status.success() {
        return None;
    }
    std::str::from_utf8(&sample.stdout)
        .ok()?
        .split_whitespace()
        .map(str::parse::<u64>)
        .sum::<Result<u64, _>>()
        .ok()
}
