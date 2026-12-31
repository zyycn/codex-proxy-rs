//! 宿主模型目录、执行与父调用内的按需事件读取

use super::{
    HostClient, Models,
    callback::{callback, control_call, empty_callback, invalid},
    pending_read::PendingRead,
};
use crate::{
    PluginFault,
    call::host::{self, ModelEventBatch},
};

impl Models<'_> {
    /// 读取所选 Key 可见的模型目录
    pub async fn list(
        self,
        query: host::ModelListRequest,
    ) -> Result<host::ModelListResult, PluginFault> {
        control_call(self.0, host::MODELS_LIST, query).await
    }

    /// 等待模型子请求完成，返回已结算的执行信息和有界事件批次
    pub async fn execute(
        self,
        request: host::ModelExecuteRequest,
        body: Vec<u8>,
    ) -> Result<(host::ModelExecuteResult, ModelEventBatch), PluginFault> {
        let (result, payload): (host::ModelExecuteResult, _) =
            callback(self.0, host::MODEL_EXECUTE, request, body).await?;
        let batch = decode_batch(result.events, &payload)?;
        Ok((result, batch))
    }

    /// 打开单消费者模型流，宿主在父调用结束时回收剩余资源
    pub async fn execute_stream(
        self,
        request: host::ModelExecuteRequest,
        body: Vec<u8>,
    ) -> Result<ModelStream, PluginFault> {
        let (result, payload): (host::ModelStreamResult, _) =
            callback(self.0, host::MODEL_EXECUTE_STREAM, request, body).await?;
        if result.stream.is_empty() || !payload.is_empty() {
            return Err(invalid());
        }
        Ok(ModelStream {
            host: self.0.clone(),
            request_id: result.request_id,
            stream: Some(result.stream),
            read: PendingRead::default(),
        })
    }
}

/// 父调用内的模型子请求，取消单次读取等待后继续原读取
pub struct ModelStream {
    host: HostClient,
    request_id: String,
    stream: Option<String>,
    read: PendingRead<Result<(bool, ModelEventBatch), PluginFault>>,
}

impl ModelStream {
    #[must_use]
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// 按完整编码批次的字节预算读取，预算不足时可调大后重读
    /// 中断等待后使用原预算继续，读完或关闭后返回 None
    pub async fn read(
        &mut self,
        maximum_bytes: u32,
    ) -> Result<Option<ModelEventBatch>, PluginFault> {
        let Some(stream) = &self.stream else {
            return Ok(None);
        };
        let (end, batch) = self
            .read
            .run(|| {
                let host = self.host.clone();
                let request = host::ModelStreamReadRequest {
                    stream: stream.clone(),
                    maximum_bytes,
                };
                async move {
                    let (result, payload): (host::ModelStreamReadResult, _) =
                        callback(&host, host::MODEL_STREAM_READ, request, Vec::new()).await?;
                    if payload.len() > maximum_bytes as usize || (!result.end && result.events == 0)
                    {
                        return Err(invalid());
                    }
                    Ok((result.end, decode_batch(result.events, &payload)?))
                }
            })
            .await?;
        if end {
            self.stream = None;
        }
        Ok((!batch.events.is_empty()).then_some(batch))
    }

    /// 提前结束子请求，释放宿主流，重复关闭不再发起回调
    pub async fn close(&mut self) -> Result<(), PluginFault> {
        if let Some(stream) = &self.stream {
            empty_callback(
                &self.host,
                host::MODEL_STREAM_CLOSE,
                host::ModelStreamCloseRequest {
                    stream: stream.clone(),
                },
                Vec::new(),
            )
            .await?;
            self.stream = None;
            self.read.clear();
        }
        Ok(())
    }
}

fn decode_batch(events: u32, payload: &[u8]) -> Result<ModelEventBatch, PluginFault> {
    if events == 0 && payload.is_empty() {
        return Ok(ModelEventBatch::default());
    }
    let batch = ModelEventBatch::decode(payload).map_err(|_| invalid())?;
    if batch.events.len() != events as usize {
        return Err(invalid());
    }
    Ok(batch)
}
