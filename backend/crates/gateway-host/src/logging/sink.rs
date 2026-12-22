//! 非阻塞文件日志接收与后台批量写入，错误记录保留独立容量，关闭时排空

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use futures::future::BoxFuture;
use gateway_core::health::{HealthProbe, HealthState};
use tracing_subscriber::fmt::MakeWriter;

use super::channel::{FileChannel, Rejection, Reservation};
use super::writer::RotatingLogWriter;

const WRITE_BATCH: usize = 64;

enum Command {
    Write(Vec<u8>, Reservation),
    Shutdown,
}

#[derive(Default)]
pub(super) struct LogHealth {
    write_failures: AtomicU64,
    maintenance_failures: AtomicU64,
    rejected_records: AtomicU64,
    rejected_errors: AtomicU64,
}

impl LogHealth {
    pub(super) fn write_failed(&self, kind: io::ErrorKind) {
        if self.write_failures.fetch_add(1, Ordering::Relaxed) == 0 {
            eprintln!("file_logging: log completeness compromised; write failure ({kind:?})");
        }
    }

    pub(super) fn maintenance_failed(&self, kind: io::ErrorKind) {
        if self.maintenance_failures.fetch_add(1, Ordering::Relaxed) == 0 {
            eprintln!("file_logging: archive/retention maintenance failed ({kind:?})");
        }
    }

    fn rejected(&self, important: bool) {
        self.rejected_records.fetch_add(1, Ordering::Relaxed);
        if important {
            self.rejected_errors.fetch_add(1, Ordering::Relaxed);
        }
        // 接收路径只更新状态，不能回退到 stderr 或递归打印新的拥堵日志
    }
}

impl HealthProbe for LogHealth {
    fn name(&self) -> &'static str {
        "file_logging"
    }

    fn check(&self) -> BoxFuture<'_, HealthState> {
        Box::pin(async move {
            let failures = self.write_failures.load(Ordering::Relaxed);
            let rejected = self.rejected_records.load(Ordering::Relaxed);
            let errors = self.rejected_errors.load(Ordering::Relaxed);
            if failures > 0 || rejected > 0 {
                return HealthState::Unhealthy(format!(
                    "log completeness compromised: {failures} write/flush failures, {rejected} rejected records ({errors} warnings/errors) since startup"
                ));
            }
            let failures = self.maintenance_failures.load(Ordering::Relaxed);
            if failures > 0 {
                return HealthState::Degraded(format!(
                    "log archive/retention maintenance failed {failures} times since startup"
                ));
            }
            HealthState::Healthy
        })
    }
}

#[derive(Clone)]
pub(super) struct FileLogSink {
    sender: mpsc::Sender<Command>,
    channel: Arc<FileChannel>,
    important: bool,
    health: Arc<LogHealth>,
}

pub(super) struct FileLogGuard {
    pub(super) channel: Arc<FileChannel>,
    sender: mpsc::Sender<Command>,
    worker: Option<JoinHandle<()>>,
    health: Arc<LogHealth>,
}

impl FileLogSink {
    pub(super) fn spawn(
        mut writer: RotatingLogWriter,
        name: &'static str,
        health: Arc<LogHealth>,
        channel: Arc<FileChannel>,
    ) -> io::Result<(Self, FileLogGuard)> {
        let (sender, receiver) = mpsc::channel();
        let worker_health = Arc::clone(&health);
        let worker = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let mut reservations = Vec::with_capacity(WRITE_BATCH);
                'consume: while let Ok(mut command) = receiver.recv() {
                    for index in 0..WRITE_BATCH {
                        match command {
                            Command::Write(bytes, reservation) => {
                                if let Err(error) = writer.write_all(&bytes) {
                                    worker_health.write_failed(error.kind());
                                }
                                reservations.push(reservation);
                            }
                            Command::Shutdown => break 'consume,
                        }
                        if index + 1 == WRITE_BATCH {
                            break;
                        }
                        match receiver.try_recv() {
                            Ok(next) => command = next,
                            Err(_) => break,
                        }
                    }
                    if let Err(error) = writer.flush() {
                        worker_health.write_failed(error.kind());
                    }
                    // 缓冲刷入文件后才归还额度，慢输出不能让在途记录逃逸预算
                    reservations.clear();
                }
                if let Err(error) = writer.sync() {
                    worker_health.write_failed(error.kind());
                }
            })?;
        Ok((
            Self {
                sender: sender.clone(),
                channel: Arc::clone(&channel),
                important: false,
                health: Arc::clone(&health),
            },
            FileLogGuard {
                channel,
                sender,
                worker: Some(worker),
                health,
            },
        ))
    }
}

impl<'a> MakeWriter<'a> for FileLogSink {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }

    fn make_writer_for(&'a self, metadata: &tracing::Metadata<'_>) -> Self::Writer {
        let mut writer = self.clone();
        writer.important = *metadata.level() <= tracing::Level::WARN;
        writer
    }
}

impl Write for FileLogSink {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let bytes = buffer.len().saturating_add(std::mem::size_of::<Command>());
        let result = self
            .channel
            .reserve(bytes, self.important)
            .and_then(|reservation| {
                self.sender
                    .send(Command::Write(buffer.to_vec(), reservation))
                    .map_err(|_| Rejection::Closed)
            });
        if let Err(reason) = result {
            self.channel.rejected(reason);
            self.health.rejected(self.important);
        }
        // tracing 的 writer 失败回退可能同步写 stderr；缺口由独立健康状态报告
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for FileLogGuard {
    fn drop(&mut self) {
        // 仅进程关闭时等待已接收日志落盘，请求侧不承担排空责任
        let _ = self.sender.send(Command::Shutdown);
        if self
            .worker
            .take()
            .is_some_and(|worker| worker.join().is_err())
        {
            self.health.write_failed(io::ErrorKind::BrokenPipe);
        }
    }
}
