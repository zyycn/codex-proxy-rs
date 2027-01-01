//! 公开服务复用 Operation 声明的输入输出及同一次服务中间件分派

use super::{Accounts, Settings, Usage};
use crate::call::services::{Operation, ServiceError, accounts, settings, usage};

macro_rules! service_methods {
    ($domain:ident, $contract:ident;
        $(
            $(#[$doc:meta])*
            fn $method:ident($($input:ident)?) => $operation:ident;
        )+
    ) => {
        impl $domain<'_> {
            $(
                $(#[$doc])*
                pub async fn $method(
                    self $(, $input: <$contract::$operation as Operation>::Input)?,
                ) -> Result<<$contract::$operation as Operation>::Output, ServiceError> {
                    self.0.service::<$contract::$operation>(service_methods!(@input $($input)?)).await
                }
            )+
        }
    };
    (@input $input:ident) => { $input };
    (@input) => { () };
}

service_methods! {
    Settings, settings;

    /// 读取当前运行设置及配置版本
    fn load() => Load;
    /// 按期望版本替换运行设置，并传递变更审计上下文
    fn replace(input) => Replace;
    /// 预览提示词改写结果
    fn preview_prompt_rewrite(input) => PreviewPromptRewrite;
    /// 预览隐私策略结果
    fn preview_privacy_policy(input) => PreviewPrivacyPolicy;
    /// 检查管理 API 密钥是否存在
    fn api_key_exists() => ApiKeyExists;
    /// 重新生成管理 API 密钥
    fn regenerate_api_key(input) => RegenerateApiKey;
    /// 删除管理 API 密钥
    fn delete_api_key(input) => DeleteApiKey;
    /// 读取计价目录
    fn pricing() => Pricing;
    /// 预览同步计价目录的变更
    fn preview_pricing_sync() => PreviewPricingSync;
    /// 按预览结果和所选模型同步计价目录
    fn sync_pricing(input) => Sync;
    /// 更新指定 Provider 和模型的计价配置
    fn update_pricing(input) => Update;
    /// 读取 Provider 的客户端画像选项
    fn client_profile_options(provider) => ClientProfileOptions;
    /// 预览指定 Provider 的客户端画像
    fn preview_client_profile(input) => PreviewClientProfile;
}

service_methods! {
    Accounts, accounts;

    /// 查询账号订阅，保留未取得订阅的空值
    fn get_subscription(input) => GetSubscription;
    /// 查询账号自动重置状态
    fn get_reset_credit_automation(account_id) => GetResetCreditAutomation;
    /// 启用或停用账号自动重置
    fn set_reset_credit_automation(input) => SetResetCreditAutomation;
}

service_methods! {
    Usage, usage;

    /// 分页读取用量明细
    fn list_records(input) => ListRecords;
    /// 按标识读取单条用量明细
    fn get_record(input) => GetRecord;
    /// 批量写入用量明细
    fn write_records(input) => WriteRecords;
    /// 基于指定的用量与价格试算费用
    fn evaluate_pricing(input) => EvaluatePricing;
    /// 分页读取用量聚合
    fn list_aggregates(input) => ListAggregates;
    /// 批量写入用量聚合
    fn write_aggregates(input) => WriteAggregates;
}
