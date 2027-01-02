//! 预热固定使用目标账号和模型组，沿正常准入与生成链路消费到终态

use super::{AntigravityProvider, candidates::Target};
use crate::transport::{sent, text_generation, unsent};
use futures::StreamExt;
use gateway_core::{
    account::{AccountSelectionPolicy, ProviderAccount, RotationStrategy},
    engine::{AccountAttemptContext, AttemptContext, ModelRequestId, RequestAttemptContext},
    error::{ProviderError, ProviderErrorKind as Kind},
    event::{FinishReason, GatewayEvent},
    lifecycle::CancellationToken,
    policy::ClientApiKeyId,
    routing::UpstreamModelId,
    upstream::UpstreamSendState,
};
use std::{
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

const WARMUP_TIMEOUT: Duration = Duration::from_secs(30);

impl AntigravityProvider {
    /// 仅当确定未发送生成请求且可跳过本模型时返回 Ok(false)，供同组模型继续尝试
    pub(crate) async fn dispatch_warmup(
        self: Arc<Self>,
        account: &ProviderAccount,
        model: &str,
        prompt: &str,
        group: &str,
    ) -> Result<bool, ProviderError> {
        if account.provider() != &self.kind || account.authentication_kind() != "oauth" {
            return Ok(false);
        }
        let deadline = Instant::now() + WARMUP_TIMEOUT;
        let expires_at = SystemTime::now() + WARMUP_TIMEOUT;
        let prepare = async {
            let model = UpstreamModelId::new(model).map_err(|_| unsent(Kind::InvalidRequest))?;
            let operation = text_generation(prompt)?;
            let profile = self
                .credentials
                .request_profile()
                .await
                .map_err(super::unavailable)?;
            let request = RequestAttemptContext::new(
                ModelRequestId::new(format!("req_{}", Uuid::now_v7().simple()))
                    .map_err(|_| unsent(Kind::ProviderInfrastructureUnavailable))?,
                ClientApiKeyId::new("antigravity_warmup")
                    .map_err(|_| unsent(Kind::ProviderInfrastructureUnavailable))?,
            )
            .with_request_profile(Some(profile.frozen()));
            let ctx = AttemptContext::new(
                request,
                NonZeroU32::MIN,
                expires_at,
                AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN),
                AccountAttemptContext::new(Default::default(), Some(account.id().clone()), None),
                None,
                CancellationToken::new(),
            );
            self.execute_model(&operation, model, ctx, Target::Warmup { account, group })
                .await
        };
        let mut stream = match timeout_at(deadline, prepare).await {
            Err(_) => return Err(unsent(Kind::Timeout)),
            Ok(Err(error))
                if error.send_state() == UpstreamSendState::NotSent
                    && matches!(
                        error.kind(),
                        Kind::NoEligibleAccount
                            | Kind::AccountPoolQuotaExhausted
                            | Kind::AccountCapacityUnavailable
                    ) =>
            {
                return Ok(false);
            }
            Ok(result) => result?,
        };
        // HTTP 成功或收到首包都无法证明本次生成完整结束
        let mut completed = false;
        while let Some(event) = timeout_at(deadline, stream.next())
            .await
            .map_err(|_| ProviderError::new(Kind::Timeout, UpstreamSendState::Ambiguous))?
        {
            for fact in event?.canonical_facts() {
                if let GatewayEvent::Completed(meta) = fact {
                    completed = matches!(
                        meta.finish_reason(),
                        Some(FinishReason::Stop | FinishReason::Length)
                    );
                }
            }
        }
        if !completed {
            return Err(sent(Kind::Protocol));
        }
        Ok(true)
    }
}
