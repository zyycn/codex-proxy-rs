//! 业务备份的元数据和父调用内单消费者读取

use super::{HostClient, SessionError, pending_read::PendingRead};
use crate::{ErrorCode, PluginFault, call::host as wire};

/// 已完成的压缩归档，按需读取，不在插件内缓存整份文件
pub struct BackupArchive {
    host: HostClient,
    metadata: wire::BackupMetadata,
    remaining: u64,
    read: PendingRead<Result<Vec<u8>, PluginFault>>,
}

impl HostClient {
    /// 在当前父调用内生成一份新业务归档，不创建内置存储任务
    ///
    /// # Errors
    /// 导出名额占用、快照或审计失败、父调用终结时返回错误
    pub async fn create_backup(&self) -> Result<BackupArchive, PluginFault> {
        let reply = self
            .call(wire::BACKUP_CREATE, serde_json::json!({}), vec![])
            .await
            .map_err(SessionError::into_plugin_fault)?;
        let metadata: wire::BackupMetadata =
            serde_json::from_value(reply.result).map_err(|_| invalid())?;
        if !reply.payload.is_empty() || metadata.backup_id.is_empty() || metadata.size_bytes == 0 {
            return Err(invalid());
        }
        Ok(BackupArchive {
            host: self.clone(),
            remaining: metadata.size_bytes,
            metadata,
            read: PendingRead::default(),
        })
    }
}

impl BackupArchive {
    #[must_use]
    pub fn metadata(&self) -> &wire::BackupMetadata {
        &self.metadata
    }

    /// 读取下一块压缩字节，结束或关闭后返回 None
    /// 取消单次等待后再次读取会继续同一次回调
    ///
    /// # Errors
    /// 句柄失效、内容截断或父调用终结时返回错误
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, PluginFault> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let chunk = self
            .read
            .run(|| {
                let host = self.host.clone();
                // 响应流的信用窗口可能在恢复等待之前变化，按发起读取时的上限校验
                let maximum_bytes = host
                    .maximum_stream_chunk_bytes()
                    .min(wire::BACKUP_CHUNK_BYTES);
                let remaining = self.remaining;
                let params = serde_json::json!({
                    "stream": self.metadata.backup_id,
                    "maximum_bytes": maximum_bytes,
                });
                async move {
                    let reply = host
                        .call(wire::BACKUP_STREAM_READ, params, vec![])
                        .await
                        .map_err(SessionError::into_plugin_fault)?;
                    let size = reply.payload.len();
                    if reply.result != serde_json::json!({})
                        || size == 0
                        || size > maximum_bytes
                        || size as u64 > remaining
                    {
                        return Err(invalid());
                    }
                    Ok(reply.payload)
                }
            })
            .await?;
        self.remaining -= chunk.len() as u64;
        Ok(Some(chunk))
    }

    /// 提前释放归档，重复关闭或读完后关闭不再调用宿主
    ///
    /// # Errors
    /// 父调用终结或句柄失效时返回错误
    pub async fn close(&mut self) -> Result<(), PluginFault> {
        if self.remaining != 0 {
            let reply = self
                .host
                .call(
                    wire::BACKUP_STREAM_CLOSE,
                    serde_json::json!({"stream": self.metadata.backup_id}),
                    vec![],
                )
                .await
                .map_err(SessionError::into_plugin_fault)?;
            if reply.result != serde_json::json!({}) || !reply.payload.is_empty() {
                return Err(invalid());
            }
            self.read.clear();
            self.remaining = 0;
        }
        Ok(())
    }
}

fn invalid() -> PluginFault {
    PluginFault::new(ErrorCode::InvalidInput, "invalid backup callback response")
}
