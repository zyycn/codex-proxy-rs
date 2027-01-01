//! 受信插件工程的 Cargo 测试、本地模拟调用与源码监听

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime},
};

use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{ChildStdout, Command},
};

use crate::{Failure, Outcome, Report};

#[derive(clap::Args)]
pub(crate) struct TestArgs {
    /// 受信的插件工程目录，运行其中的 Rust 构建脚本和测试
    #[arg(long = "project", value_name = "DIR", default_value = ".")]
    root: PathBuf,
}

#[derive(clap::Args)]
pub(crate) struct DevArgs {
    #[command(flatten)]
    project: TestArgs,
    /// 本地模拟请求的合成文本，1 到 4096 字节，勿传凭据
    #[arg(long, default_value = "hello")]
    input: String,
    /// 监听插件清单和后端源码，变更后重新运行，按 Ctrl+C 退出
    #[arg(long)]
    watch: bool,
}

pub(crate) fn test(args: TestArgs) -> Outcome {
    run(&args.root, None, false)
}

pub(crate) fn dev(args: DevArgs) -> Outcome {
    if !(1..=4096).contains(&args.input.len()) {
        return Err(Failure::new(
            "invalid_input",
            "模拟请求正文须为 1 到 4096 字节",
        ));
    }
    run(&args.project.root, Some(&args.input), args.watch)
}

fn run(root: &Path, input: Option<&str>, watch: bool) -> Outcome {
    let manifest = root.join("backend/Cargo.toml");
    if !manifest.is_file() {
        return Err(Failure::new("project_missing", "找不到插件后端工程")
            .file(&manifest)
            .hint("请用 --project 指定包含 backend/Cargo.toml 的受信工程"));
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Failure::new("runtime_failed", "无法启动本地测试环境"))?
        .block_on(execute(root, input, watch))
}

fn cargo(root: &Path, input: Option<&str>) -> Command {
    let mut command = Command::new("cargo");
    command
        .current_dir(root)
        .args(["test", "--manifest-path", "backend/Cargo.toml", "--locked"])
        .env_remove("RUST_TEST_NOCAPTURE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    if let Some(text) = input {
        command
            .args(["--test", "main", "--", "--ignored", "--exact", "dev"])
            .env("CPR_PLUGIN_DEV_INPUT", text);
    } else {
        command.args(["--no-fail-fast", "--"]);
    }
    command.args(["--format", "terse", "--color", "never"]);
    command
}

async fn execute(root: &Path, input: Option<&str>, watch: bool) -> Outcome {
    let mut files = watch.then(|| snapshot(root)).transpose()?;
    #[cfg(unix)]
    let stop = stop_signal().map_err(|_| Failure::new("signal_failed", "无法监听进程退出信号"))?;
    #[cfg(not(unix))]
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        let mut change = std::pin::pin!(async {
            tokio::select! {
                biased;
                _ = &mut stop => Err(Failure::new("interrupted", "本地测试已中断")),
                result = changed(root, files.as_mut()) => result,
            }
        });
        let mut child = cargo(root, input).spawn().map_err(|_| {
            Failure::new("cargo_unavailable", "无法启动 Cargo").hint("请检查工程目录和 Rust 工具链")
        })?;
        #[cfg(unix)]
        let group = child.id();
        let stdout = child.stdout.take().ok_or_else(read_failure)?;
        let counts = tokio::spawn(Counts::read(stdout));
        let status = tokio::select! {
            biased;
            reason = &mut change => {
                #[cfg(unix)]
                kill_group(group)?;
                #[cfg(not(unix))]
                child.start_kill().map_err(|_| read_failure())?;
                child.wait().await.map_err(|_| read_failure())?;
                counts.abort();
                reason?;
                continue;
            }
            result = child.wait() => result,
        };
        // Cargo 退出后，测试拉起的插件可能仍持有输出管道
        #[cfg(unix)]
        kill_group(group)?;
        let status = status.map_err(|_| read_failure())?;
        let counts = counts
            .await
            .map_err(|_| read_failure())?
            .map_err(|_| read_failure())?;
        let result = counts.report(status.success(), input.is_some());
        if !watch {
            return result;
        }
        if result.is_ok() {
            eprintln!("本地模拟调用通过，等待工程变更");
        } else {
            eprintln!("本地模拟调用失败，等待工程变更");
        }
        change.await?;
    }
}

#[cfg(unix)]
fn kill_group(id: Option<u32>) -> Result<(), Failure> {
    use nix::{
        errno::Errno,
        sys::signal::{Signal, killpg},
        unistd::Pid,
    };

    let pid = id
        .and_then(|id| i32::try_from(id).ok())
        .ok_or_else(read_failure)?;
    match killpg(Pid::from_raw(pid), Signal::SIGKILL) {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(_) => Err(Failure::new("cleanup_failed", "无法停止测试进程组")),
    }
}

#[cfg(unix)]
fn stop_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    // 创建独立进程组前先订阅，避免刚启动 Cargo 时收到信号却留下子进程
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    })
}

fn read_failure() -> Failure {
    Failure::new("test_io", "无法读取本地测试状态")
}

#[derive(Default)]
struct Counts {
    passed: u64,
    failed: u64,
    ignored: u64,
    filtered_out: u64,
}

impl Counts {
    // 稳定版 libtest 只提供文本摘要，丢弃任意长度的子进程输出与失败正文
    async fn read(stdout: ChildStdout) -> io::Result<Self> {
        let mut stdout = BufReader::new(stdout);
        let mut counts = Self::default();
        let mut line = Vec::new();
        let mut continued = false;
        loop {
            line.clear();
            if (&mut stdout).take(256).read_until(b'\n', &mut line).await? == 0 {
                break;
            }
            let complete = line.ends_with(b"\n");
            if !continued
                && complete
                && let Ok(text) = std::str::from_utf8(&line)
            {
                counts.add(text);
            }
            continued = !complete;
        }
        Ok(counts)
    }

    fn add(&mut self, line: &str) -> Option<()> {
        let mut fields = line
            .strip_prefix("test result: ok. ")
            .or_else(|| line.strip_prefix("test result: FAILED. "))?
            .split("; ");
        let passed: u64 = fields.next()?.strip_suffix(" passed")?.parse().ok()?;
        let failed: u64 = fields.next()?.strip_suffix(" failed")?.parse().ok()?;
        let ignored: u64 = fields.next()?.strip_suffix(" ignored")?.parse().ok()?;
        fields.next()?.strip_suffix(" measured")?;
        let filtered: u64 = fields.next()?.strip_suffix(" filtered out")?.parse().ok()?;
        self.passed = self.passed.saturating_add(passed);
        self.failed = self.failed.saturating_add(failed);
        self.ignored = self.ignored.saturating_add(ignored);
        self.filtered_out = self.filtered_out.saturating_add(filtered);
        Some(())
    }

    fn report(&self, success: bool, dev: bool) -> Outcome {
        let data = json!({
            "passed": self.passed,
            "failed": self.failed,
            "ignored": self.ignored,
            "filtered_out": self.filtered_out,
        });
        let summary = format!(
            "通过 {} 项，失败 {} 项，忽略 {} 项",
            self.passed, self.failed, self.ignored
        );
        if !success || self.failed > 0 {
            let hint = if dev {
                "请在受信环境中检查依赖、锁文件及 main 测试目标里的 #[ignore] dev 用例"
            } else {
                "请在受信环境中运行 cargo test --manifest-path backend/Cargo.toml --locked 查看详情"
            };
            return Err(
                Failure::new("test_failed", format!("Cargo 测试未通过，已统计{summary}"))
                    .hint(hint)
                    .data(data),
            );
        }
        if self.passed == 0 {
            return Err(Failure::new("no_tests", "未发现实际通过的测试")
                .hint(if dev {
                    "请在 backend/tests/main.rs 中提供 #[ignore] dev 用例"
                } else {
                    "请检查是否有可运行的 Rust 测试"
                })
                .data(data));
        }
        Ok(Report::new(summary).data(data))
    }
}

type Snapshot = BTreeMap<PathBuf, (SystemTime, u64)>;

fn snapshot(root: &Path) -> Result<Snapshot, Failure> {
    fn visit(path: PathBuf, files: &mut Snapshot) -> io::Result<()> {
        let meta = match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        if meta.is_file() {
            files.insert(path, (meta.modified()?, meta.len()));
        } else if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                if entry.file_name() != "target" && entry.file_name() != ".git" {
                    visit(entry.path(), files)?;
                }
            }
        }
        Ok(())
    }
    let mut files = Snapshot::new();
    // 自定义 Cargo 构建目录及测试写入的临时状态都可能在 backend 下
    for path in [
        "plugin.json",
        "backend/Cargo.toml",
        "backend/Cargo.lock",
        "backend/build.rs",
        "backend/src",
        "backend/tests",
    ] {
        visit(root.join(path), &mut files)
            .map_err(|_| Failure::new("watch_failed", "无法读取监听目录").file(root))?;
    }
    Ok(files)
}

async fn changed(root: &Path, files: Option<&mut Snapshot>) -> Result<(), Failure> {
    let Some(files) = files else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let current = snapshot(root)?;
        if current != *files {
            *files = current;
            return Ok(());
        }
    }
}
