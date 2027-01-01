//! 当前实例的私有状态读写，沿用宿主命名空间及版本约束

use super::{State, callback::control_call};
use crate::{PluginFault, call::host};

impl State<'_> {
    /// 读取当前记录，键不存在时返回空记录
    pub async fn get(
        self,
        request: host::StateGetRequest,
    ) -> Result<host::StateGetResult, PluginFault> {
        control_call(self.0, host::STATE_GET, request).await
    }

    /// 创建记录或按指定版本更新，冲突时不重试
    pub async fn put(
        self,
        request: host::StatePutRequest,
    ) -> Result<host::StatePutResult, PluginFault> {
        control_call(self.0, host::STATE_PUT, request).await
    }

    /// 按指定版本删除记录
    pub async fn delete(
        self,
        request: host::StateDeleteRequest,
    ) -> Result<host::StateDeleteResult, PluginFault> {
        control_call(self.0, host::STATE_DELETE, request).await
    }
}
