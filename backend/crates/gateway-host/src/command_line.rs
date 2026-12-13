//! 插件命令的日志目录隔离与终止信号监听

use std::fs::{self, File, TryLockError};
use std::io;

use gateway_core::lifecycle::CancellationToken;

use crate::config::LoggingConfig;

pub(super) fn prepare_logging(config: &mut LoggingConfig) -> io::Result<Option<File>> {
    // stdout 留给命令结果，文件通道不能归档网关或其他命令正在写入的分片
    config.stdout = false;
    if !config.has_file_output() {
        return Ok(None);
    }
    let root = config.file.directory.join("cli");
    let mut index = 0_usize;
    loop {
        let directory = root.join(index.to_string());
        fs::create_dir_all(&directory)?;
        // 复用空闲目录以延续保留期清理，锁文件留在原处以免并发进程锁住不同文件
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join(".lock"))?;
        match lock.try_lock() {
            Ok(()) => {
                config.file.directory = directory;
                return Ok(Some(lock));
            }
            Err(TryLockError::WouldBlock) => index += 1,
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

pub(super) struct Guard {
    signal: tokio::task::JoinHandle<()>,
    _log_lock: Option<File>,
}

impl Guard {
    pub(super) fn start(cancellation: CancellationToken, log_lock: Option<File>) -> Self {
        let signal = tokio::spawn(async move {
            crate::serve::wait_for_shutdown(&cancellation).await;
        });
        Self {
            signal,
            _log_lock: log_lock,
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.signal.abort();
    }
}
