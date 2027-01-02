//! 管理端按账号和 Key 批量查询实时队位和租约

use super::*;
use crate::{SessionState, admin::AdminJson};
use gateway_core::{account::ProviderAccountId, policy::ClientApiKeyId};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = QueueQuery))]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Query {
    #[serde(default)]
    account_ids: Vec<String>,
    #[serde(default)]
    client_key_ids: Vec<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = QueueCounts))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Counts {
    #[cfg_attr(feature = "openapi", schema(required = true))]
    in_flight: Option<usize>,
    #[cfg_attr(feature = "openapi", schema(required = true))]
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

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = QueueAccount))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    account_id: String,
    ordinary: Counts,
    reserved: Counts,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = QueueClientKey))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClientKey {
    client_key_id: String,
    #[serde(flatten)]
    counts: Counts,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema), schema(as = QueueSnapshot))]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    accounts: Vec<Account>,
    client_keys: Vec<ClientKey>,
}

pub(super) const PATH: &str = "/api/admin/queues";

#[cfg_attr(feature = "openapi", utoipa::path(
    post, path = PATH, operation_id = "queue_snapshot", request_body = Query,
    responses((status = 200, body = Snapshot))
))]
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
        .map_err(|_| AdminError::invalid_field("accountIds"))?;
    let keys = query
        .client_key_ids
        .into_iter()
        .map(ClientApiKeyId::new)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| AdminError::invalid_field("clientKeyIds"))?;
    let snapshot = state
        .admin_services()
        .observability()
        .queue_snapshot(&auth.context().principal, accounts, keys)
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        Snapshot {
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
        },
    ))
}
