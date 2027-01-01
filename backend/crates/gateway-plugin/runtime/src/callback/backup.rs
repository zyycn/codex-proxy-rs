//! 业务归档回调，导出与读取共用进程内名额，文件只归当前父调用所有

use super::{CallResources, admin, denied, invalid};
use crate::RpcReply;
use gateway_admin::{
    BackupExporter, model::backup::build_download_file_name, ports::backup::BackupArchive,
};
use gateway_plugin_sdk::{CallContext, ErrorCode, PluginFault, call::host as wire};
use std::sync::{Arc, Weak};
use tokio::{
    io::AsyncReadExt as _,
    sync::{OwnedSemaphorePermit, Semaphore},
};

super::dispatch::methods! {
    Create => wire::BACKUP_CREATE,
    Read => wire::BACKUP_STREAM_READ,
    Close => wire::BACKUP_STREAM_CLOSE,
}

pub(crate) struct BackupPort {
    service: Weak<BackupExporter>,
    slots: Arc<Semaphore>,
}

impl BackupPort {
    pub(crate) fn new(service: &Arc<BackupExporter>) -> Self {
        Self {
            service: Arc::downgrade(service),
            slots: Arc::new(Semaphore::new(1)),
        }
    }
}

pub(super) type ArchiveSlot = tokio::sync::Mutex<Option<Archive>>;

pub(super) struct Archive {
    source: BackupArchive,
    remaining: u64,
    _permit: OwnedSemaphorePermit,
}

pub(super) async fn call(
    port: Option<&BackupPort>,
    context: &CallContext,
    call: &CallResources,
    method: Method,
    params: serde_json::Value,
    payload: &[u8],
) -> Result<RpcReply, PluginFault> {
    if !payload.is_empty() {
        return Err(invalid());
    }
    let slot = call.backup.get_or_init(Box::default);
    let mut current = if method == Method::Close {
        // 允许取消 read 等待后立即关闭，等已发出的本地读取交还文件
        slot.lock().await
    } else {
        slot.try_lock()
            .map_err(|_| PluginFault::new(ErrorCode::Conflict, "备份归档正在操作中"))?
    };
    match method {
        Method::Create => {
            if params != serde_json::json!({}) {
                return Err(invalid());
            }
            let unavailable = || PluginFault::new(ErrorCode::Fault, "备份导出服务不可用");
            let port = port.ok_or_else(unavailable)?;
            let service = port.service.upgrade().ok_or_else(unavailable)?;
            let permit =
                port.slots.clone().try_acquire_owned().map_err(|_| {
                    PluginFault::new(ErrorCode::Capacity, "已有插件正在导出或读取备份")
                })?;
            let source = service
                .create(
                    &admin::mutation_context(context),
                    call.cancellation.child_token(),
                )
                .await
                .map_err(admin::map_admin_error)?;
            let metadata = wire::BackupMetadata {
                file_name: build_download_file_name(&source.backup_id),
                backup_id: source.backup_id.clone(),
                size_bytes: source.size_bytes,
                sha256: source.sha256.clone(),
            };
            let result = serde_json::to_value(metadata).map_err(|_| invalid())?;
            let _active = call.active_state()?;
            *current = Some(Archive {
                remaining: source.size_bytes,
                source,
                _permit: permit,
            });
            Ok(RpcReply {
                result,
                payload: vec![],
            })
        }
        Method::Read => {
            let request: wire::StreamRead =
                serde_json::from_value(params).map_err(|_| invalid())?;
            let archive = current
                .as_mut()
                .filter(|a| a.source.backup_id == request.stream)
                .ok_or_else(denied)?;
            let maximum = (request.maximum_bytes as usize).min(wire::BACKUP_CHUNK_BYTES);
            if maximum == 0 {
                return Err(invalid());
            }
            let size = archive.remaining.min(maximum as u64);
            let mut payload = vec![0; usize::try_from(size).map_err(|_| invalid())?];
            if archive
                .source
                .reader
                .read_exact(&mut payload)
                .await
                .is_err()
            {
                current.take();
                return Err(PluginFault::new(ErrorCode::Fault, "读取备份归档失败"));
            }
            archive.remaining -= size;
            if archive.remaining == 0 {
                current.take();
            }
            Ok(RpcReply {
                result: serde_json::json!({}),
                payload,
            })
        }
        Method::Close => {
            let request: wire::StreamClose =
                serde_json::from_value(params).map_err(|_| invalid())?;
            if current
                .as_ref()
                .is_some_and(|a| a.source.backup_id != request.stream)
            {
                return Err(denied());
            }
            current.take();
            Ok(RpcReply {
                result: serde_json::json!({}),
                payload: vec![],
            })
        }
    }
}
