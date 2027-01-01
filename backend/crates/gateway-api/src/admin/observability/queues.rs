//! 管理端按账号和 Key 批量查询实时队位和租约

use super::*;
use crate::{SessionState, admin::AdminJson};
use gateway_core::{account::ProviderAccountId, policy::ClientApiKeyId};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Query {
    #[serde(default)]
    account_ids: Vec<String>,
    #[serde(default)]
    client_key_ids: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Counts {
    in_flight: Option<usize>,
    waiting: Option<usize>,
}

impl From<domain::QueueCounts> for Counts {
    fn from(value: domain::QueueCounts) -> Self {
        Self {
            in_flight: value.in_flight,
            waiting: value.waiting,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    account_id: String,
    ordinary: Counts,
    reserved: Counts,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientKey {
    client_key_id: String,
    #[serde(flatten)]
    counts: Counts,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    accounts: Vec<Account>,
    client_keys: Vec<ClientKey>,
}

pub(super) async fn read<S>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(query): AdminJson<Query>,
) -> Result<impl IntoResponse, AdminError>
where
    S: SessionState + Send + Sync,
{
    let accounts = query
        .account_ids
        .into_iter()
        .map(ProviderAccountId::new)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| map_wire_error(WireValidationError::new("accountIds")))?;
    let keys = query
        .client_key_ids
        .into_iter()
        .map(ClientApiKeyId::new)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| map_wire_error(WireValidationError::new("clientKeyIds")))?;
    let snapshot = state
        .admin_services()
        .observability()
        .queue_snapshot(&auth.context().principal, accounts, keys)
        .await
        .map_err(map_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(Snapshot {
            accounts: snapshot
                .accounts
                .into_iter()
                .map(|item| Account {
                    account_id: item.account_id.as_str().to_owned(),
                    ordinary: item.ordinary.into(),
                    reserved: item.reserved.into(),
                })
                .collect(),
            client_keys: snapshot
                .client_keys
                .into_iter()
                .map(|(id, counts)| ClientKey {
                    client_key_id: id.as_str().to_owned(),
                    counts: counts.into(),
                })
                .collect(),
        }),
    ))
}
