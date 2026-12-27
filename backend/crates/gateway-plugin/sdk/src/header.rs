//! RPC 帧头只描述控制信息和载荷分段，业务对象由帧编解码器还原

use crate::CallBudgets;
use serde::{Deserialize, Serialize};

/// 序列化到帧头的 JSON，各消息只接受自身定义的分段
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum FrameHeader {
    Hello {
        data_bytes: usize,
    },
    Ready {
        protocol_version: u32,
        incarnation: String,
        call_budgets: CallBudgets,
    },
    Call {
        id: u64,
        method: String,
        context_bytes: usize,
        data_bytes: usize,
    },
    Result {
        id: u64,
        data_bytes: usize,
    },
    Error {
        id: u64,
        data_bytes: usize,
    },
    Callback {
        id: u64,
        parent_id: u64,
        method: String,
        data_bytes: usize,
    },
    Suspend {
        id: u64,
        epoch: u64,
    },
    Resume {
        id: u64,
        epoch: u64,
    },
    Resumed {
        id: u64,
        epoch: u64,
    },
    CallbackConsumed {
        id: u64,
        parent_id: u64,
    },
    Cancel {
        id: u64,
    },
    Cancelled {
        id: u64,
    },
    Stream {
        id: u64,
        sequence: u64,
        more: bool,
    },
    Credit {
        id: u64,
        bytes: u32,
        frames: u32,
    },
    /// 零长度只表示流成功结束，错误终态必须携带完整的错误对象
    End {
        id: u64,
        data_bytes: usize,
    },
    // 空结构体也会拒绝未声明字段，避免无字段控制消息吞掉错误的分段声明
    Quiesce {},
    Shutdown {},
}
