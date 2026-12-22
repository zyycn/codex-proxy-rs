//! 管理事务提交后的账号派生状态失效与运行快照发布

use gateway_core::{account::ProviderAccountId, routing::ConfigRevision, runtime::SnapshotControl};

use crate::{
    model::{AdminError, Revision},
    ports::{
        peer::PeerUpstreamService,
        provider::{AccountFactsChange, ProviderAdmin},
    },
};

pub(super) async fn publish_committed(
    snapshot: &dyn SnapshotControl,
    revision: Revision,
) -> Result<(), AdminError> {
    let revision = ConfigRevision::new(revision.get())
        .map_err(|_| AdminError::internal("已提交的配置版本不合法"))?;
    snapshot.publish_committed(revision).await;
    Ok(())
}

// 仅用于单个平台的提交，跨平台批量设置需等所有平台完成失效后再统一发布
pub(super) async fn publish_account_changes(
    peer: Option<&dyn PeerUpstreamService>,
    provider: &dyn ProviderAdmin,
    snapshot: &dyn SnapshotControl,
    revision: Revision,
    change: AccountFactsChange<'_>,
) -> Result<(), AdminError> {
    notify_account_facts_changed(peer, provider, change).await;
    publish_committed(snapshot, revision).await
}

pub(super) async fn notify_account_facts_changed(
    peer: Option<&dyn PeerUpstreamService>,
    provider: &dyn ProviderAdmin,
    change: AccountFactsChange<'_>,
) {
    provider.account_facts_changed(change).await;
    if let Some(peer) = peer {
        for id in change.ids {
            if let Err(error) = peer.account_changed(id).await {
                tracing::warn!(account_id = %id, error = %error, "upstream information cache invalidation failed");
            }
        }
    }
}

pub(super) async fn notify_account_unavailable(
    peer: Option<&dyn PeerUpstreamService>,
    provider: &dyn ProviderAdmin,
    id: &ProviderAccountId,
) {
    if let Some(peer) = peer {
        peer.forget(id);
    }
    provider.account_unavailable(id).await;
}
