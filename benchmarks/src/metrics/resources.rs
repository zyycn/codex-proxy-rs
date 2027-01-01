//! 在负载进程外抽样网关资源。缺失值为空，短场景不强求周期采样。

use serde_json::{Value, json};
use std::time::Instant;
use tokio::process::Command;

pub(crate) struct Resources {
    start: Instant,
    samples: Vec<Value>,
}

impl Resources {
    pub(crate) fn new() -> Self {
        Self {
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
        self.samples
            .push(json!({"elapsed_s":self.start.elapsed().as_secs_f64(),"rss_kib":rss,"fds":fds}));
    }

    pub(crate) fn finish(self) -> Value {
        let peak = |key: &str| self.samples.iter().filter_map(|s| s[key].as_u64()).max();
        json!({"peak_rss_kib":peak("rss_kib"),"peak_fds":peak("fds"),"samples":self.samples})
    }
}
