//! 插件创建自有分组、Key 与修改成员关系的类型化宿主客户端

use crate::{PluginFault, call::resources};

use super::{Groups, Keys, callback::payload_call};

impl Groups<'_> {
    /// 幂等创建或读取本实例分组，不覆盖管理员修改的现有属性
    ///
    /// # Errors
    /// 实例版本或输入不合法，或者宿主写入失败时返回错误
    pub async fn ensure(
        self,
        request: resources::GroupEnsureRequest,
    ) -> Result<resources::ManagedResource, PluginFault> {
        payload_call(self.0, resources::GROUP_ENSURE, request).await
    }

    /// 增量修改本实例分组的成员；保留账号在其他分组中的成员关系
    ///
    /// # Errors
    /// 实例版本、资源归属或输入不合法，或者宿主写入失败时返回错误
    pub async fn change_members(
        self,
        request: resources::GroupMembersChange,
    ) -> Result<resources::GroupMembersChanged, PluginFault> {
        payload_call(self.0, resources::GROUP_MEMBERS, request).await
    }
}

impl Keys<'_> {
    /// 幂等创建或读取仅绑定本实例分组的 Key；不返回密钥明文
    ///
    /// # Errors
    /// 实例版本、资源归属或输入不合法，或者宿主写入失败时返回错误
    pub async fn ensure(
        self,
        request: resources::KeyEnsureRequest,
    ) -> Result<resources::ManagedResource, PluginFault> {
        payload_call(self.0, resources::KEY_ENSURE, request).await
    }
}
