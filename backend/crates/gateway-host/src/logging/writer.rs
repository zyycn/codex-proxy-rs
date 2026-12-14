//! 按大小与时间轮转、压缩已关闭分片，按自然日期或实际时长清理

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use chrono::{NaiveDate, Utc};
use flate2::{Compression, write::GzEncoder};

use super::sink::LogHealth;

#[derive(Clone, Copy)]
pub(super) enum LogRetention {
    CalendarDays(usize),
    Elapsed(Duration),
}

pub(super) struct RotatingLogWriter {
    timezone: gateway_core::time::DeploymentTimeZone,
    directory: PathBuf,
    prefix: &'static str,
    maximum_bytes: u64,
    retention: LogRetention,
    opened_at: Instant,
    date: NaiveDate,
    segment: usize,
    bytes_written: u64,
    file: BufWriter<File>,
    health: Arc<LogHealth>,
    archive: Option<ArchiveWorker>,
}

struct ArchiveWorker {
    active: Arc<Mutex<PathBuf>>,
    wake: mpsc::SyncSender<()>,
    thread: JoinHandle<()>,
}

impl ArchiveWorker {
    fn start(writer: &RotatingLogWriter, path: PathBuf) -> io::Result<Self> {
        let directory = writer.directory.clone();
        let prefix = writer.prefix;
        let retention = writer.retention;
        let timezone = writer.timezone;
        let health = Arc::clone(&writer.health);
        let active = Arc::new(Mutex::new(path));
        let current = Arc::clone(&active);
        // 待压缩分片已经在磁盘上，连续轮转只需保留一次唤醒
        let (wake, receiver) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name(format!("{prefix}-archive"))
            .spawn(move || {
                // 启动先补做中断的归档，之后仅在轮转时扫描
                for () in std::iter::once(()).chain(receiver) {
                    let result = managed_log_files(&directory, prefix).and_then(|mut files| {
                        // 先列目录再取活动路径，扫描期间新开的分片也要排除
                        // 压缩和清理都不持锁，只处理本次快照中的文件
                        let path = current
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        archive_closed_files(&mut files, &path, &health);
                        cleanup_log_files(files, retention, timezone, Some(&path))
                    });
                    if let Err(error) = result {
                        health.maintenance_failed(error.kind());
                    }
                }
            })?;
        Ok(Self {
            active,
            wake,
            thread,
        })
    }
}

impl RotatingLogWriter {
    pub(super) fn open(
        directory: PathBuf,
        prefix: &'static str,
        maximum_bytes: u64,
        retention: LogRetention,
        health: Arc<LogHealth>,
        timezone: gateway_core::time::DeploymentTimeZone,
        async_compression: bool,
    ) -> io::Result<Self> {
        fs::create_dir_all(&directory)?;
        let date = timezone.local(Utc::now()).date_naive();
        cleanup_log_files(
            managed_log_files(&directory, prefix)?,
            retention,
            timezone,
            None,
        )?;
        let latest = managed_log_files(&directory, prefix)?
            .into_iter()
            .filter(|entry| entry.date == date)
            .max_by_key(|entry| (entry.segment, entry.compressed));
        let (segment, bytes_written) = match latest {
            Some(entry)
                if matches!(retention, LogRetention::CalendarDays(_))
                    && !entry.compressed
                    && entry.path.metadata()?.len() < maximum_bytes =>
            {
                (entry.segment, entry.path.metadata()?.len())
            }
            Some(entry) => (next_segment(entry.segment)?, 0),
            None => (0, 0),
        };
        let path = directory.join(log_file_name(prefix, date, segment));
        let file = open_log_segment(&path)?;
        let mut writer = Self {
            timezone,
            directory,
            prefix,
            maximum_bytes,
            retention,
            opened_at: Instant::now(),
            date,
            segment,
            bytes_written,
            file: BufWriter::with_capacity(64 * 1024, file),
            health,
            archive: None,
        };
        // 重启后恢复未完成归档，正在写入的文件不参与压缩
        if async_compression {
            writer.archive = Some(ArchiveWorker::start(&writer, path)?);
        } else {
            let mut files = managed_log_files(&writer.directory, prefix)?;
            archive_closed_files(&mut files, &path, &writer.health);
        }
        Ok(writer)
    }

    fn rotate_if_required(&mut self, incoming_bytes: usize) -> io::Result<()> {
        let date = self.timezone.local(Utc::now()).date_naive();
        let day_changed = date != self.date;
        let size_exceeded = self.bytes_written > 0
            && self.bytes_written.saturating_add(incoming_bytes as u64) > self.maximum_bytes;
        // 小流量转储也需及时关闭分片，避免小数保留期仍要等自然日切换才能生效
        let age_exceeded = match self.retention {
            LogRetention::CalendarDays(_) => false,
            LogRetention::Elapsed(duration) => {
                self.opened_at.elapsed() >= duration.min(Duration::from_secs(3600))
            }
        };
        if !day_changed && !size_exceeded && !age_exceeded {
            return Ok(());
        }
        self.sync()?;
        let segment = if day_changed {
            managed_log_files(&self.directory, self.prefix)?
                .into_iter()
                .filter(|entry| entry.date == date)
                .map(|entry| entry.segment)
                .max()
                .map_or(Ok(0), next_segment)?
        } else {
            next_segment(self.segment)?
        };
        let path = self
            .directory
            .join(log_file_name(self.prefix, date, segment));
        // 创建新文件和更新活动路径之间，归档线程不能把新文件当成已关闭分片
        let archive = self.archive.as_ref().map(|worker| {
            let active = worker
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (&worker.wake, active)
        });
        let file = open_log_segment(&path)?;
        let bytes_written = file.metadata()?.len();
        // 新文件打开成功后才能提交轮转状态
        self.file = BufWriter::with_capacity(64 * 1024, file);
        let (previous_date, previous_segment) = (self.date, self.segment);
        self.date = date;
        self.segment = segment;
        self.bytes_written = bytes_written;
        self.opened_at = Instant::now();
        if let Some((wake, mut active)) = archive {
            *active = path;
            drop(active);
            if let Err(mpsc::TrySendError::Disconnected(_)) = wake.try_send(()) {
                self.health.maintenance_failed(io::ErrorKind::BrokenPipe);
            }
            return Ok(());
        }
        let previous =
            self.directory
                .join(log_file_name(self.prefix, previous_date, previous_segment));
        if let Err(error) = compress_log_file(&previous) {
            self.health.maintenance_failed(error.kind());
        }
        // 维护失败不能丢弃触发轮转的日志记录
        if let Err(error) = managed_log_files(&self.directory, self.prefix)
            .and_then(|files| cleanup_log_files(files, self.retention, self.timezone, Some(&path)))
        {
            self.health.maintenance_failed(error.kind());
        }
        Ok(())
    }

    pub(super) fn sync(&mut self) -> io::Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_all()
    }
}

impl Drop for RotatingLogWriter {
    fn drop(&mut self) {
        if let Some(worker) = self.archive.take() {
            // 写线程结束后不再产生轮转，等待最后一次归档完成
            drop(worker.wake);
            if worker.thread.join().is_err() {
                self.health.maintenance_failed(io::ErrorKind::BrokenPipe);
            }
        }
    }
}

impl Write for RotatingLogWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.rotate_if_required(buffer.len())?;
        if let Err(error) = self.file.write_all(buffer) {
            self.bytes_written = self.file.get_ref().metadata()?.len();
            return Err(error);
        }
        self.bytes_written = self.bytes_written.saturating_add(buffer.len() as u64);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn next_segment(segment: usize) -> io::Result<usize> {
    segment
        .checked_add(1)
        .ok_or_else(|| io::Error::other("log segment sequence exhausted"))
}

fn open_log_segment(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

fn log_file_name(prefix: &str, date: NaiveDate, segment: usize) -> String {
    if segment == 0 {
        format!("{prefix}.{date}.log")
    } else {
        format!("{prefix}.{date}.{segment}.log")
    }
}

struct ManagedLogFile {
    date: NaiveDate,
    segment: usize,
    compressed: bool,
    path: PathBuf,
}

fn managed_log_files(directory: &Path, prefix: &str) -> io::Result<Vec<ManagedLogFile>> {
    let mut files = Vec::new();
    let prefix = format!("{prefix}.");
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(body) = name.strip_prefix(&prefix) else {
            continue;
        };
        let (body, compressed) = match body.strip_suffix(".log.gz") {
            Some(body) => (body, true),
            None => match body.strip_suffix(".log") {
                Some(body) => (body, false),
                None => continue,
            },
        };
        let (date, segment) = body
            .split_once('.')
            .map_or((body, Some(0)), |(date, segment)| {
                (date, segment.parse::<usize>().ok())
            });
        if let (Ok(date), Some(segment)) = (NaiveDate::parse_from_str(date, "%Y-%m-%d"), segment) {
            files.push(ManagedLogFile {
                date,
                segment,
                compressed,
                path: entry.path(),
            });
        }
    }
    Ok(files)
}

fn archive_closed_files(files: &mut [ManagedLogFile], active: &Path, health: &LogHealth) {
    for entry in files {
        if entry.compressed || entry.path == active {
            continue;
        }
        match compress_log_file(&entry.path) {
            Ok(archive) => {
                entry.path = archive;
                entry.compressed = true;
            }
            Err(error) => health.maintenance_failed(error.kind()),
        }
    }
}

fn cleanup_log_files(
    files: Vec<ManagedLogFile>,
    retention: LogRetention,
    timezone: gateway_core::time::DeploymentTimeZone,
    active_path: Option<&Path>,
) -> io::Result<()> {
    let retention_days = match retention {
        LogRetention::CalendarDays(days) => days,
        LogRetention::Elapsed(duration) => {
            let now = SystemTime::now();
            for entry in files {
                if active_path == Some(entry.path.as_path()) {
                    continue;
                }
                let modified = entry.path.metadata()?.modified()?;
                if now
                    .duration_since(modified)
                    .is_ok_and(|age| age >= duration)
                {
                    fs::remove_file(entry.path)?;
                }
            }
            return Ok(());
        }
    };
    let today = timezone.local(Utc::now()).date_naive();
    let days =
        u64::try_from(retention_days).map_err(|_| io::Error::other("log retention overflow"))?;
    let cutoff = today
        .checked_sub_days(chrono::Days::new(days))
        .unwrap_or(NaiveDate::MIN);
    let mut dates = BTreeMap::<NaiveDate, Vec<PathBuf>>::new();
    for entry in files {
        dates.entry(entry.date).or_default().push(entry.path);
    }
    for (date, paths) in dates {
        if date >= cutoff
            || active_path.is_some_and(|active| paths.iter().any(|path| path == active))
        {
            continue;
        }
        // 用较近的文件名日期或实际写入日期保护整组，避免时区切换后提前清理
        let mut latest = date;
        for path in &paths {
            let modified: chrono::DateTime<Utc> = path.metadata()?.modified()?.into();
            latest = latest.max(timezone.local(modified).date_naive());
        }
        if latest >= cutoff {
            continue;
        }
        for path in paths {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn compress_log_file(path: &Path) -> io::Result<PathBuf> {
    let mut source = File::open(path)?;
    let modified = source.metadata()?.modified()?;
    let archive = path.with_extension("log.gz");
    let temporary = path.with_extension("log.gz.tmp");
    // 只有已关闭且由当前写入器管理的分段才能拥有此临时归档
    let output = File::create(&temporary)?;
    let mut encoder = GzEncoder::new(output, Compression::fast());
    io::copy(&mut source, &mut encoder)?;
    let output = encoder.finish()?;
    output.set_modified(modified)?;
    output.sync_all()?;
    fs::rename(&temporary, &archive)?;
    // 完整归档同步并发布后才能删除原文件
    fs::remove_file(path)?;
    Ok(archive)
}
