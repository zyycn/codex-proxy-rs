//! 非秘密 Key 目录与预算管理的类型化调用

use crate::{
    PluginFault,
    call::{
        host::{KEYS_LIST, KeyListRequest, KeyListResult},
        key_budgets,
    },
};

use super::{
    Keys,
    callback::{control_call, payload_call},
};

impl Keys<'_> {
    /// 读取当前预算窗口及配置版本，不开启窗口
    ///
    /// # Errors
    /// Key 不存在或宿主读取失败时返回错误
    pub async fn get_budget_window(
        self,
        request: key_budgets::GetKeyBudgetWindowRequest,
    ) -> Result<key_budgets::KeyBudgetWindow, PluginFault> {
        payload_call(self.0, key_budgets::GET_WINDOW, request).await
    }

    /// 幂等设置预算窗口；已被后续变更替代的操作返回冲突
    ///
    /// # Errors
    /// 参数无效、版本冲突、Key 不存在或宿主写入失败时返回错误
    pub async fn set_budget_window(
        self,
        request: key_budgets::SetKeyBudgetWindowRequest,
    ) -> Result<key_budgets::SetKeyBudgetWindowResult, PluginFault> {
        payload_call(self.0, key_budgets::SET_WINDOW, request).await
    }

    /// 只读查询单个 Key 的预算，不开启或重置窗口
    ///
    /// # Errors
    /// Key 不存在或宿主读取失败时返回错误
    pub async fn get_budget(
        self,
        request: key_budgets::GetKeyBudgetRequest,
    ) -> Result<key_budgets::KeyBudget, PluginFault> {
        payload_call(self.0, key_budgets::GET, request).await
    }

    /// 更新指定日／周上限；省略项不变，零表示不限，不清零用量
    ///
    /// # Errors
    /// 参数无效、Key 不存在或宿主写入失败时返回错误
    pub async fn update_budget_limits(
        self,
        request: key_budgets::UpdateKeyBudgetLimitsRequest,
    ) -> Result<key_budgets::UpdateKeyBudgetLimitsResult, PluginFault> {
        payload_call(self.0, key_budgets::UPDATE_LIMITS, request).await
    }

    /// 查询 Key 的非秘密身份；调用与父资源保持关联
    ///
    /// # Errors
    /// 分页参数不合法，或者宿主读取失败时返回错误
    pub async fn list(self, query: KeyListRequest) -> Result<KeyListResult, PluginFault> {
        control_call(self.0, KEYS_LIST, query).await
    }

    /// 清零并关闭指定周期，保留限额，下次使用时重新开启；结果未知时不能盲目重试
    ///
    /// # Errors
    /// 实例过期、Key 不存在、宿主写入失败时返回错误
    pub async fn reset_budget(
        self,
        request: key_budgets::ResetKeyBudgetRequest,
    ) -> Result<key_budgets::ResetKeyBudgetResult, PluginFault> {
        payload_call(self.0, key_budgets::RESET, request).await
    }
}
