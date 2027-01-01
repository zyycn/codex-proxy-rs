//! 非秘密 Key 目录与预算管理的类型化调用

use crate::call::{
    host::{KEYS_LIST, KeyListRequest, KeyListResult},
    key_budgets,
};

use super::{Keys, callback::resource_methods};

impl Keys<'_> {
    resource_methods! {
        /// 读取当前预算窗口及配置版本，不开启窗口
        ///
        /// # Errors
        /// Key 不存在或宿主读取失败时返回错误
        fn get_budget_window(request: key_budgets::GetKeyBudgetWindowRequest)
            -> key_budgets::KeyBudgetWindow
            = payload_call(key_budgets::GET_WINDOW);

        /// 幂等设置预算窗口，已被后续变更替代的操作返回冲突
        ///
        /// # Errors
        /// 参数无效、版本冲突、Key 不存在或宿主写入失败时返回错误
        fn set_budget_window(request: key_budgets::SetKeyBudgetWindowRequest)
            -> key_budgets::SetKeyBudgetWindowResult
            = payload_call(key_budgets::SET_WINDOW);

        /// 只读查询单个 Key 的预算，不开启或重置窗口
        ///
        /// # Errors
        /// Key 不存在或宿主读取失败时返回错误
        fn get_budget(request: key_budgets::GetKeyBudgetRequest) -> key_budgets::KeyBudget
            = payload_call(key_budgets::GET);

        /// 更新指定日／周上限，省略项不变，零表示不限，不清零用量
        ///
        /// # Errors
        /// 参数无效、Key 不存在或宿主写入失败时返回错误
        fn update_budget_limits(request: key_budgets::UpdateKeyBudgetLimitsRequest)
            -> key_budgets::UpdateKeyBudgetLimitsResult
            = payload_call(key_budgets::UPDATE_LIMITS);

        /// 查询 Key 的非秘密身份，调用与父资源保持关联
        ///
        /// # Errors
        /// 分页参数不合法，或者宿主读取失败时返回错误
        fn list(query: KeyListRequest) -> KeyListResult = control_call(KEYS_LIST);

        /// 清零并关闭指定周期，保留限额，下次使用时重新开启，结果未知时不能盲目重试
        ///
        /// # Errors
        /// 实例过期、Key 不存在、宿主写入失败时返回错误
        fn reset_budget(request: key_budgets::ResetKeyBudgetRequest)
            -> key_budgets::ResetKeyBudgetResult
            = payload_call(key_budgets::RESET);
    }
}
