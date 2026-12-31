//! 公开服务复用 Operation 声明的输入输出及同一次服务中间件分派

use super::{Accounts, Settings, Usage};
use crate::call::services::{Operation, ServiceError, accounts, settings, usage};

macro_rules! service {
    ($method:ident, $operation:ty, $description:literal) => {
        #[doc = $description]
        pub async fn $method(self) -> Result<<$operation as Operation>::Output, ServiceError> {
            self.0.service::<$operation>(()).await
        }
    };
    ($method:ident($input:ident), $operation:ty, $description:literal) => {
        #[doc = $description]
        pub async fn $method(
            self,
            $input: <$operation as Operation>::Input,
        ) -> Result<<$operation as Operation>::Output, ServiceError> {
            self.0.service::<$operation>($input).await
        }
    };
}

impl Settings<'_> {
    service!(load, settings::Load, "读取当前运行设置及配置版本");
    service!(
        replace(input),
        settings::Replace,
        "按期望版本替换运行设置，并传递变更审计上下文"
    );
    service!(
        preview_prompt_rewrite(input),
        settings::PreviewPromptRewrite,
        "预览提示词改写结果"
    );
    service!(
        preview_privacy_policy(input),
        settings::PreviewPrivacyPolicy,
        "预览隐私策略结果"
    );
    service!(
        api_key_exists,
        settings::ApiKeyExists,
        "检查管理 API 密钥是否存在"
    );
    service!(
        regenerate_api_key(input),
        settings::RegenerateApiKey,
        "重新生成管理 API 密钥"
    );
    service!(
        delete_api_key(input),
        settings::DeleteApiKey,
        "删除管理 API 密钥"
    );
    service!(pricing, settings::Pricing, "读取计价目录");
    service!(
        preview_pricing_sync,
        settings::PreviewPricingSync,
        "预览同步计价目录的变更"
    );
    service!(
        sync_pricing(input),
        settings::Sync,
        "按预览结果和所选模型同步计价目录"
    );
    service!(
        update_pricing(input),
        settings::Update,
        "更新指定 Provider 和模型的计价配置"
    );
    service!(
        client_profile_options(provider),
        settings::ClientProfileOptions,
        "读取 Provider 的客户端画像选项"
    );
    service!(
        preview_client_profile(input),
        settings::PreviewClientProfile,
        "预览指定 Provider 的客户端画像"
    );
}

impl Accounts<'_> {
    service!(
        get_subscription(input),
        accounts::GetSubscription,
        "查询账号订阅，保留未取得订阅的空值"
    );
    service!(
        get_reset_credit_automation(account_id),
        accounts::GetResetCreditAutomation,
        "查询账号自动重置状态"
    );
    service!(
        set_reset_credit_automation(input),
        accounts::SetResetCreditAutomation,
        "启用或停用账号自动重置"
    );
}

impl Usage<'_> {
    service!(list_records(input), usage::ListRecords, "分页读取用量明细");
    service!(
        get_record(input),
        usage::GetRecord,
        "按标识读取单条用量明细"
    );
    service!(
        write_records(input),
        usage::WriteRecords,
        "批量写入用量明细"
    );
    service!(
        evaluate_pricing(input),
        usage::EvaluatePricing,
        "基于指定的用量与价格试算费用"
    );
    service!(
        list_aggregates(input),
        usage::ListAggregates,
        "分页读取用量聚合"
    );
    service!(
        write_aggregates(input),
        usage::WriteAggregates,
        "批量写入用量聚合"
    );
}
