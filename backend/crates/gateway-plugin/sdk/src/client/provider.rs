//! 独立平台实例的端点读取与管理回调

use super::{
    Accounts, Credentials, Empty, Endpoints, Groups, Models,
    callback::{self, payload_call},
};
use crate::{PluginFault, call::provider};

impl Endpoints<'_> {
    /// 按需读取当前端点的下一个输入块，宿主返回空载荷表示输入结束
    ///
    /// # Errors
    /// 调用已取消、输入读取失败或收到无效响应时返回错误
    pub async fn read(self) -> Result<Option<provider::EndpointChunk>, PluginFault> {
        let (metadata, bytes): (serde_json::Value, _) =
            callback::callback(self.0, provider::ENDPOINT_READ, Empty {}, Vec::new()).await?;
        if !metadata.as_object().is_some_and(serde_json::Map::is_empty) {
            return Err(callback::invalid());
        }
        if bytes.is_empty() {
            return Ok(None);
        }
        provider::EndpointChunk::decode(&bytes)
            .map(Some)
            .map_err(|_| callback::invalid())
    }
}

impl Accounts<'_> {
    /// 列出本实例账号的非敏感视图
    ///
    /// # Errors
    /// 无权访问当前实例或读取失败时返回错误
    pub async fn list_provider_accounts(
        self,
    ) -> Result<Vec<provider::ProviderAccount>, PluginFault> {
        payload_call(self.0, provider::LIST_PROVIDER_ACCOUNTS, Empty {}).await
    }

    /// 创建或按版本更新本实例的一个账号
    ///
    /// # Errors
    /// 实例、凭据或账号版本不合法或保存失败时返回错误
    pub async fn save_provider_account(
        self,
        request: provider::SaveProviderAccount,
    ) -> Result<provider::ProviderAccount, PluginFault> {
        payload_call(self.0, provider::SAVE_PROVIDER_ACCOUNT, request).await
    }

    /// 删除本实例的指定版本账号
    ///
    /// # Errors
    /// 账号归属、版本或删除前提不符或删除失败时返回错误
    pub async fn delete_provider_account(
        self,
        request: provider::DeleteProviderAccount,
    ) -> Result<(), PluginFault> {
        payload_call(self.0, provider::DELETE_PROVIDER_ACCOUNT, request).await
    }
}

impl Credentials<'_> {
    /// 读取本实例自有账号的凭据，禁止将结果转发到页面或日志
    ///
    /// # Errors
    /// 归属或凭据版本不符或读取失败时返回错误
    pub async fn provider_credential(
        self,
        request: provider::ProviderCredentialRequest,
    ) -> Result<provider::ProviderCredential, PluginFault> {
        payload_call(self.0, provider::PROVIDER_CREDENTIAL, request).await
    }
}

impl Groups<'_> {
    /// 列出可选分组及关联 Key 数量
    ///
    /// # Errors
    /// 当前调用无权访问分组或读取失败时返回错误
    pub async fn list_provider_groups(self) -> Result<Vec<provider::ProviderGroup>, PluginFault> {
        payload_call(self.0, provider::LIST_PROVIDER_GROUPS, Empty {}).await
    }

    /// 按账号版本替换本实例一个账号的分组成员关系
    ///
    /// # Errors
    /// 资源归属或版本不符或保存失败时返回错误
    pub async fn change_provider_groups(
        self,
        request: provider::ChangeProviderGroups,
    ) -> Result<provider::ProviderAccount, PluginFault> {
        payload_call(self.0, provider::CHANGE_PROVIDER_GROUPS, request).await
    }
}

impl Models<'_> {
    /// 读取本实例已发布目录的版本和内容
    ///
    /// # Errors
    /// 无权访问当前实例或读取失败时返回错误
    pub async fn provider_models(self) -> Result<provider::ProviderCatalog, PluginFault> {
        payload_call(self.0, provider::PROVIDER_MODELS, Empty {}).await
    }

    /// 完整替换本实例的模型目录，空集合将撤下全部模型
    ///
    /// # Errors
    /// 目录版本冲突、模型无效或发布失败时返回错误
    pub async fn publish_provider_models(
        self,
        request: provider::PublishProviderModels,
    ) -> Result<provider::ProviderCatalog, PluginFault> {
        payload_call(self.0, provider::PUBLISH_PROVIDER_MODELS, request).await
    }
}
