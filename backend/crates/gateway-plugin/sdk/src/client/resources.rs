//! 账号、队列与分组的类型化宿主客户端

use crate::{PluginFault, call::resources};

use super::{HostClient, payload_call};

impl HostClient {
    /// 比对读取到的调度设置后替换，未发生变化时返回 changed=false
    ///
    /// # Errors
    /// 设置冲突、实例已失效、参数不合法或宿主写入失败时返回错误
    pub async fn update_account_scheduling(
        &self,
        request: resources::AccountSchedulingUpdate,
    ) -> Result<resources::AccountSchedulingUpdated, PluginFault> {
        payload_call(self, resources::ACCOUNT_SCHEDULING_UPDATE, request).await
    }

    /// 按账号 ID 游标读取普通和预留池的即时占用，适合低频查询
    ///
    /// # Errors
    /// 查询参数不合法或宿主读取账号失败时返回错误
    pub async fn account_queues(
        &self,
        query: crate::call::data::AccountFactsQuery,
    ) -> Result<resources::AccountQueuePage, PluginFault> {
        payload_call(self, resources::ACCOUNT_QUEUES, query).await
    }

    /// 按 1 至 200 个 Key ID 的输入顺序读取队列，不校验 Key 是否存在
    ///
    /// # Errors
    /// 查询参数不合法或宿主快照不可用时返回错误
    pub async fn key_queues(
        &self,
        query: resources::KeyQueueQuery,
    ) -> Result<resources::KeyQueues, PluginFault> {
        payload_call(self, resources::KEY_QUEUES, query).await
    }

    /// 按管理端口径列出分组和普通池容量，页码从 1 开始
    ///
    /// # Errors
    /// 分页参数不合法或宿主读取分组失败时返回错误
    pub async fn list_groups(
        &self,
        query: resources::GroupListQuery,
    ) -> Result<resources::GroupPage, PluginFault> {
        payload_call(self, resources::GROUPS_LIST, query).await
    }

    /// 幂等创建或读取本实例分组，不覆盖管理员修改的现有属性
    ///
    /// # Errors
    /// 实例版本或输入不合法，或者宿主写入失败时返回错误
    pub async fn ensure_group(
        &self,
        request: resources::GroupEnsureRequest,
    ) -> Result<resources::ManagedResource, PluginFault> {
        payload_call(self, resources::GROUP_ENSURE, request).await
    }

    /// 增量修改本实例分组的成员；保留账号在其他分组中的成员关系
    ///
    /// # Errors
    /// 实例版本、资源归属或输入不合法，或者宿主写入失败时返回错误
    pub async fn change_group_members(
        &self,
        request: resources::GroupMembersChange,
    ) -> Result<resources::GroupMembersChanged, PluginFault> {
        payload_call(self, resources::GROUP_MEMBERS, request).await
    }

    /// 幂等创建或读取仅绑定本实例分组的 Key；不返回密钥明文
    ///
    /// # Errors
    /// 实例版本、资源归属或输入不合法，或者宿主写入失败时返回错误
    pub async fn ensure_key(
        &self,
        request: resources::KeyEnsureRequest,
    ) -> Result<resources::ManagedResource, PluginFault> {
        payload_call(self, resources::KEY_ENSURE, request).await
    }
}
