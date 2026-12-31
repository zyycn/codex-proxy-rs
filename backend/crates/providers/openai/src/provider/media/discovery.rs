//! 工具目录优先复用同一租约，分组隔离时按连接器分别发现

use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use gateway_core::{
    account::GroupFeature,
    engine::{AttemptContext, provider::ProviderStream},
    error::{ProviderError, ProviderErrorKind},
    event::{GatewayEvent, ProtocolWireEvent, ProviderEvent},
    operation::ProviderHttpRequest,
};
use gateway_protocol::openai::{OPENAI_PROTOCOL, mcp::ToolPages};

use super::{
    MediaRequest,
    allowlist::{Connector, Tool},
    protocol,
};
use crate::provider::CodexProvider;

impl CodexProvider {
    pub(in crate::provider) async fn discover_or_execute_media(
        self: Arc<Self>,
        request: &ProviderHttpRequest,
        context: AttemptContext,
        media: MediaRequest,
    ) -> Result<ProviderStream, ProviderError> {
        // 所有分组都允许两类工具时，沿用一次选号、一次发现
        if context.account_scope().is_none_or(|scope| {
            let common = scope.common_permissions();
            common.sound && common.video_understanding
        }) {
            return self.execute_media_request(request, context, media).await;
        }
        let Some((id, video)) = media.video_discovery() else {
            return self.execute_media_request(request, context, media).await;
        };
        let mut sound_context = context.clone();
        sound_context.require_group_feature(GroupFeature::Sound)?;
        let mut video_context = context;
        video_context.require_group_feature(GroupFeature::VideoUnderstanding)?;
        let mut first = match self
            .clone()
            .execute_media_request(request, sound_context, media)
            .await
        {
            Ok(stream) => stream,
            Err(error) if empty_pool(&error) => {
                return self
                    .execute_media_request(request, video_context, video)
                    .await;
            }
            Err(error) => return Err(error),
        };
        let metadata = first.metadata().clone();
        let account = metadata.account_id().ok_or_else(protocol)?;
        if video_context
            .account_scope()
            .is_none_or(|scope| scope.allows(account))
        {
            return Ok(first);
        }

        // 完整读完第一条流并归还租约，再申请视频账号，避免容量为一时相互等待
        let request = request.clone();
        let events = async_stream::try_stream! {
            let mut pages = ToolPages::default();
            let mut completion = None;
            while let Some(event) = first.next().await {
                let event = event?;
                if let Some(body) = event.wire_event().and_then(ProtocolWireEvent::raw_json_body) {
                    read_tools(&mut pages, body, Connector::Sound)?;
                } else if matches!(event.canonical_facts(), [GatewayEvent::Completed(_)]) {
                    completion = Some(event);
                } else {
                    yield event;
                }
            }
            drop(first);
            match self.execute_media_request(&request, video_context, video).await {
                Ok(mut second) => {
                    while let Some(event) = second.next().await {
                        if let Some(body) = event?.wire_event().and_then(ProtocolWireEvent::raw_json_body) {
                            read_tools(&mut pages, body, Connector::Video)?;
                        }
                    }
                }
                Err(error) if empty_pool(&error) => {}
                Err(error) => Err(error)?,
            }
            let body = serde_json::to_vec(&pages.into_reply(&id)).map_err(|_| protocol())?;
            let wire = ProtocolWireEvent::raw_json(OPENAI_PROTOCOL, Bytes::from(body)).map_err(|_| protocol())?;
            yield ProviderEvent::wire(wire);
            yield completion.ok_or_else(protocol)?;
        };
        Ok(ProviderStream::new(metadata, events, ()))
    }
}

fn empty_pool(error: &ProviderError) -> bool {
    matches!(
        error.kind(),
        ProviderErrorKind::NoEligibleAccount | ProviderErrorKind::AccountCapacityUnavailable
    )
}

fn read_tools(
    pages: &mut ToolPages,
    body: &[u8],
    connector: Connector,
) -> Result<(), ProviderError> {
    pages
        .read_page(body, |tool| {
            Tool::lookup(tool.name).is_some_and(|tool| tool.connector() == connector)
        })
        .map_err(|_| protocol())?;
    Ok(())
}
