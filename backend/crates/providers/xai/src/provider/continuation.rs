//! xAI 原生续接的账号与会话元数据，历史内容由客户端持有

use super::*;

pub(super) struct XaiSessionState {
    pub(super) account_id: String,
    pub(super) session_id: Option<String>,
    pub(super) credential_revision: Option<u64>,
}

pub(super) fn decode_xai_session_state(
    request: &GenerateRequest,
) -> Result<Option<XaiSessionState>, ProviderError> {
    request
        .provider_session_state(XAI_PROVIDER_NAME)
        .map(|state| {
            let payload = state.payload();
            // 仅读取路由元数据，旧缓存中可能存在的正文既不解码也不复制到下一轮
            let account_id = payload
                .get("account_id")
                .and_then(Value::as_str)
                .ok_or_else(protocol_not_sent)?
                .to_owned();
            let session_id = match payload.get("session_id") {
                Some(Value::String(value)) => Some(value.clone()),
                Some(Value::Null) | None => None,
                Some(_) => return Err(protocol_not_sent()),
            };
            Ok(XaiSessionState {
                account_id,
                session_id,
                credential_revision: payload.get("credential_revision").and_then(Value::as_u64),
            })
        })
        .transpose()
}

pub(super) fn encode_xai_session_state(
    state: XaiSessionState,
) -> Result<ProviderSessionState, ProviderError> {
    let mut payload = Map::from_iter([
        ("account_id".to_owned(), state.account_id.into()),
        ("session_id".to_owned(), state.session_id.into()),
    ]);
    if let Some(revision) = state.credential_revision {
        payload.insert("credential_revision".to_owned(), revision.into());
    }
    ProviderSessionState::new(XAI_PROVIDER_NAME, payload).map_err(|_| protocol_not_sent())
}

pub(super) fn continuation_account(
    context: &AttemptContext,
) -> Result<Option<ProviderAccountId>, ProviderError> {
    match (context.continuation_attempt(), context.continuation()) {
        (ContinuationAttempt::None, None) => Ok(None),
        (ContinuationAttempt::Native, Some(ContinuationBinding::Pinned(pin)))
            if pin.provider().as_str() == XAI_PROVIDER_NAME =>
        {
            Ok(Some(pin.account().clone()))
        }
        // 原生续接失效时不从网关拼装历史，也不把增量请求发给其他账号
        _ => Err(invalid_continuation()),
    }
}

pub(super) fn apply_continuation(
    request: &mut GrokResponsesRequest,
    context: &AttemptContext,
    account: &ProviderAccountId,
) -> Result<(), ProviderError> {
    let Some(continuation) = context.continuation() else {
        return Ok(());
    };
    let ContinuationBinding::Pinned(pin) = continuation else {
        return Err(invalid_continuation());
    };
    let provider = ProviderKind::new(XAI_PROVIDER_NAME).map_err(|_| protocol_not_sent())?;
    if context.continuation_attempt() != ContinuationAttempt::Native
        || !pin.matches(&provider, account)
    {
        return Err(invalid_continuation());
    }
    request.set_previous_response_id(pin.upstream_response_id().as_str());
    Ok(())
}

pub(super) fn attach_xai_session_update(
    events: &mut [ProviderEvent],
    state: &mut Option<ProviderSessionState>,
) {
    if let Some(terminal) = events.iter_mut().find(|event| {
        event
            .canonical_facts()
            .iter()
            .any(|fact| matches!(fact, GatewayEvent::Completed(_)))
    }) && let Some(state) = state.take()
    {
        terminal.attach_session_update(state);
    }
}

pub(super) fn invalid_continuation() -> ProviderError {
    ProviderError::responses_replay_required("history_unavailable", UpstreamSendState::NotSent)
}

pub(super) fn protocol_not_sent() -> ProviderError {
    provider_error(ProviderErrorKind::Protocol, UpstreamSendState::NotSent)
}
