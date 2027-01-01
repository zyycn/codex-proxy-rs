//! 插件查询账号、Key 与额度事实的类型化宿主客户端

use crate::call::{data, host};

use super::{Accounts, Credentials, Keys, callback::resource_methods};

impl Keys<'_> {
    resource_methods! {
        /// 通过宿主入口认证计划校验凭据并取得执行身份，不执行模型或记录使用事实
        ///
        /// # Errors
        /// 凭据无效、认证失败或父调用取消时返回错误
        fn verify_client(request: data::VerifyClientRequest) -> data::VerifiedClient
            = payload_call(data::CLIENT_VERIFY);

        /// 读取所选 Key 对候选账号及上游模型的有效权限，不判断健康、额度或租约
        ///
        /// # Errors
        /// 身份不可用、查询无效或父调用取消时返回错误
        fn check_access(query: data::AccessQuery) -> data::AccessFacts
            = payload_call(data::ACCESS_CHECK);

        /// 读取 Key 当前启用状态与显式分组绑定，不返回密钥
        ///
        /// # Errors
        ///
        /// Key 不存在或宿主读取失败时返回错误
        fn facts(query: data::ClientKeyFactsQuery) -> data::ClientKeyFacts
            = payload_call(data::KEYS_GET);
    }
}

impl Accounts<'_> {
    resource_methods! {
        /// 通过宿主刷新账号额度观测，返回与 quota 相同的非秘密投影
        /// 不修改上游额度，也不自动重置任何 Key
        ///
        /// # Errors
        /// 账号不支持刷新或 Provider 查询失败时返回错误
        fn refresh_quota(query: data::QuotaFactsQuery) -> data::QuotaFacts
            = payload_call(data::QUOTA_REFRESH);

        /// 分页读取账号基础事实
        ///
        /// # Errors
        ///
        /// 参数无效或宿主读取失败时返回错误
        fn facts(query: data::AccountFactsQuery) -> data::AccountFactsPage
            = payload_call(data::ACCOUNTS_LIST);

        /// 读取已有额度观测，不触发上游刷新，也不返回宿主预测结果
        ///
        /// # Errors
        ///
        /// 账号不存在或宿主读取失败时返回错误
        fn quota(query: data::QuotaFactsQuery) -> data::QuotaFacts = payload_call(data::QUOTA_GET);

        /// 按账号、额度桶和时间范围读取已保留的观测，不刷新上游
        ///
        /// # Errors
        /// 账号不存在、查询无效或宿主读取失败时返回错误
        fn quota_history(query: data::QuotaHistoryQuery) -> data::QuotaHistoryPage
            = payload_call(data::QUOTA_HISTORY);

        /// 读取已有额度窗口标签、触顶与点数事实，不触发刷新或补算
        ///
        /// # Errors
        /// 账号不存在或宿主读取失败时返回错误
        fn quota_details(query: data::QuotaFactsQuery) -> data::QuotaDetails
            = payload_call(data::QUOTA_DETAILS);

        /// 分页读取账号运行状态，不含原始凭据
        fn list(query: host::AuthListRequest) -> host::AuthListResult
            = payload_call(host::AUTH_LIST);

        /// 读取单个账号的运行状态和凭据版本
        fn get_runtime(query: host::AuthGetRequest) -> host::AuthRuntimeAccount
            = payload_call(host::AUTH_GET_RUNTIME);
    }
}

impl Credentials<'_> {
    resource_methods! {
        /// 读取指定账号的凭据，仅使用二进制载荷传输
        fn get(query: host::AuthGetRequest) -> host::AuthCredential = payload_call(host::AUTH_GET);

        /// 新建账号或按精确凭据版本替换，失败不重放
        fn save(request: host::AuthSaveRequest) -> host::AuthSaveResult
            = payload_call(host::AUTH_SAVE);
    }
}
