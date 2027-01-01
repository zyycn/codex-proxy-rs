//! 插件创建自有分组、Key 与修改成员关系的类型化宿主客户端

use crate::call::resources;

use super::{Groups, Keys, callback::resource_methods};

impl Groups<'_> {
    resource_methods! {
        /// 幂等创建或读取本实例分组，不覆盖管理员修改的现有属性
        ///
        /// # Errors
        /// 实例版本或输入不合法，或者宿主写入失败时返回错误
        fn ensure(request: resources::GroupEnsureRequest) -> resources::ManagedResource
            = payload_call(resources::GROUP_ENSURE);

        /// 增量修改本实例分组的成员，保留账号在其他分组中的成员关系
        ///
        /// # Errors
        /// 实例版本、资源归属或输入不合法，或者宿主写入失败时返回错误
        fn change_members(request: resources::GroupMembersChange) -> resources::GroupMembersChanged
            = payload_call(resources::GROUP_MEMBERS);
    }
}

impl Keys<'_> {
    resource_methods! {
        /// 幂等创建或读取仅绑定本实例分组的 Key，不返回密钥明文
        ///
        /// # Errors
        /// 实例版本、资源归属或输入不合法，或者宿主写入失败时返回错误
        fn ensure(request: resources::KeyEnsureRequest) -> resources::ManagedResource
            = payload_call(resources::KEY_ENSURE);
    }
}
