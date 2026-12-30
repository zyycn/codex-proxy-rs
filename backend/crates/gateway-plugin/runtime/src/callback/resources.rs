//! 将资源回调绑定到宿主管理端口，写入时使用宿主提供的实例身份

use super::{
    admin::{encode, map_admin_error, mutation_context},
    denied, invalid,
};
use crate::RpcReply;
use gateway_admin::{
    model::{
        AdminError,
        account_groups::{AccountGroupColor, CreateAccountGroup},
        plugin_resources::{
            AccountScheduling, AccountSchedulingUpdate, GroupMembersChange, ManagedKeyConfig,
            PluginResourceOwner,
        },
        plugins::instances::PluginInstance,
    },
    ports::plugin_resources::PluginResourceAccess,
};
use gateway_core::{engine::budget::ClientBudgetLimits, policy::RateLimits};
use gateway_plugin_sdk::{CallContext, PluginFault, call::resources};
use std::sync::{Arc, OnceLock, Weak};

pub(crate) struct PluginResourcePorts(OnceLock<Weak<dyn PluginResourceAccess>>);
impl PluginResourcePorts {
    pub(crate) const fn new() -> Self {
        Self(OnceLock::new())
    }
    pub(crate) fn bind(&self, port: &Arc<dyn PluginResourceAccess>) -> Result<(), AdminError> {
        self.0
            .set(Arc::downgrade(port))
            .map_err(|_| AdminError::conflict("插件资源端口已经绑定"))
    }
}

pub(super) struct PluginResources {
    owner: PluginResourceOwner,
    ports: Arc<PluginResourcePorts>,
}

impl PluginResources {
    pub(super) fn new(instance: &PluginInstance, ports: Arc<PluginResourcePorts>) -> Self {
        Self {
            owner: PluginResourceOwner {
                instance_id: instance.id.clone(),
                artifact_sha256: instance.artifact_sha256.clone(),
                revision: instance.revision,
            },
            ports,
        }
    }

    pub(super) async fn call(
        &self,
        context: &CallContext,
        method: &str,
        params: serde_json::Value,
        payload: &[u8],
    ) -> Result<RpcReply, PluginFault> {
        if params != serde_json::json!({}) {
            return Err(invalid());
        }
        let access = self
            .ports
            .0
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(denied)?;
        let mutation = mutation_context(context);
        match method {
            resources::ACCOUNT_SCHEDULING_UPDATE => {
                let request: resources::AccountSchedulingUpdate =
                    serde_json::from_slice(payload).map_err(|_| invalid())?;
                let command = AccountSchedulingUpdate {
                    account_id: gateway_core::account::ProviderAccountId::new(request.account_id)
                        .map_err(|_| invalid())?,
                    expected: scheduling(request.expected)?,
                    replacement: scheduling(request.replacement)?,
                };
                let changed = access
                    .update_account_scheduling(&self.owner, command, &mutation)
                    .await
                    .map_err(map_admin_error)?;
                encode(&resources::AccountSchedulingUpdated { changed })
            }
            resources::ACCOUNT_QUEUES => account_queues(access.as_ref(), payload).await,
            resources::KEY_QUEUES => key_queues(access.as_ref(), payload).await,
            resources::GROUPS_LIST => groups(access.as_ref(), payload).await,
            resources::GROUP_ENSURE => {
                let request: resources::GroupEnsureRequest =
                    serde_json::from_slice(payload).map_err(|_| invalid())?;
                let value = access
                    .ensure_group(
                        &self.owner,
                        request.resource_key,
                        CreateAccountGroup {
                            permissions: Default::default(),
                            model_access: Default::default(),
                            fast_mode: gateway_core::account::FastMode::Default,
                            name: request.name,
                            description: request.description,
                            color: AccountGroupColor::parse(&request.color).ok_or_else(invalid)?,
                        },
                        &mutation,
                    )
                    .await
                    .map_err(map_admin_error)?;
                encode(&resources::ManagedResource {
                    id: value.id,
                    name: value.name,
                    enabled: value.enabled,
                })
            }
            resources::KEY_ENSURE => {
                let request: resources::KeyEnsureRequest =
                    serde_json::from_slice(payload).map_err(|_| invalid())?;
                let value = access
                    .ensure_key(
                        &self.owner,
                        request.resource_key,
                        request.group_resource_keys,
                        ManagedKeyConfig {
                            name: request.name,
                            limits: RateLimits {
                                max_concurrency: request.max_concurrency,
                                requests_per_minute: request.requests_per_minute,
                            },
                            budget: ClientBudgetLimits {
                                daily_usd: request
                                    .daily_limit_usd
                                    .parse()
                                    .map_err(|_| invalid())?,
                                weekly_usd: request
                                    .weekly_limit_usd
                                    .parse()
                                    .map_err(|_| invalid())?,
                            },
                        },
                        &mutation,
                    )
                    .await
                    .map_err(map_admin_error)?;
                encode(&resources::ManagedResource {
                    id: value.id,
                    name: value.name,
                    enabled: value.enabled,
                })
            }
            resources::GROUP_MEMBERS => {
                let request: resources::GroupMembersChange =
                    serde_json::from_slice(payload).map_err(|_| invalid())?;
                let value = access
                    .change_members(
                        &self.owner,
                        GroupMembersChange {
                            resource_key: request.resource_key,
                            add: request.add,
                            remove: request.remove,
                        },
                        &mutation,
                    )
                    .await
                    .map_err(map_admin_error)?;
                encode(&resources::GroupMembersChanged {
                    added: value.added,
                    removed: value.removed,
                })
            }
            _ => Err(invalid()),
        }
    }
}

fn scheduling(value: resources::AccountScheduling) -> Result<AccountScheduling, PluginFault> {
    Ok(AccountScheduling {
        name: value.name,
        enabled: value.enabled,
        concurrency_limit: gateway_core::account::AccountConcurrencyLimit::new(
            value.concurrency_limit,
        ),
        weight: gateway_core::account::AccountWeight::new(value.weight).ok_or_else(invalid)?,
        group_ids: value
            .group_ids
            .into_iter()
            .map(gateway_core::routing::AccountGroupId::new)
            .collect::<Result<_, _>>()
            .map_err(|_| invalid())?,
    })
}

fn counts(value: gateway_admin::model::plugin_resources::QueueCounts) -> resources::QueueCounts {
    resources::QueueCounts {
        waiting: value.waiting.map(|v| v as u64),
        in_flight: value.in_flight.map(|v| v as u64),
    }
}

async fn account_queues(
    access: &dyn PluginResourceAccess,
    payload: &[u8],
) -> Result<RpcReply, PluginFault> {
    let page = access
        .account_queues(super::data::account_query(payload)?)
        .await
        .map_err(map_admin_error)?;
    encode(&resources::AccountQueuePage {
        max_waiting: page.max_waiting,
        guardian_reserved_concurrency: page.guardian_reserved_concurrency,
        next_cursor: page.next_cursor.map(|id| id.as_str().to_owned()),
        accounts: page
            .accounts
            .into_iter()
            .map(|row| {
                let a = row.account;
                resources::AccountQueue {
                    account_id: a.id,
                    provider_id: a.provider_kind.as_str().to_owned(),
                    scheduling: resources::AccountScheduling {
                        name: a.name,
                        enabled: a.enabled,
                        concurrency_limit: a.concurrency_limit.map_or(0, |v| v.get()),
                        weight: a.weight.get(),
                        group_ids: a
                            .groups
                            .into_iter()
                            .map(|g| g.id.as_str().to_owned())
                            .collect(),
                    },
                    available: row.available,
                    maximum_concurrency: row.maximum_concurrency,
                    ordinary: counts(row.ordinary),
                    reserved: counts(row.reserved),
                }
            })
            .collect(),
    })
}

async fn key_queues(
    access: &dyn PluginResourceAccess,
    payload: &[u8],
) -> Result<RpcReply, PluginFault> {
    let query: resources::KeyQueueQuery = serde_json::from_slice(payload).map_err(|_| invalid())?;
    let ids = query
        .client_key_ids
        .into_iter()
        .map(gateway_core::policy::ClientApiKeyId::new)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid())?;
    let result = access.key_queues(&ids).await.map_err(map_admin_error)?;
    encode(&resources::KeyQueues {
        max_waiting: result.max_waiting,
        keys: ids
            .into_iter()
            .zip(result.counts)
            .map(|(id, value)| resources::KeyQueue {
                client_key_id: id.as_str().to_owned(),
                counts: counts(value),
            })
            .collect(),
    })
}

async fn groups(
    access: &dyn PluginResourceAccess,
    payload: &[u8],
) -> Result<RpcReply, PluginFault> {
    let query: resources::GroupListQuery =
        serde_json::from_slice(payload).map_err(|_| invalid())?;
    if query.page == 0 {
        return Err(invalid());
    }
    let page = access
        .groups(
            gateway_admin::model::account_groups::AccountGroupListQuery {
                page: query.page,
                page_size: gateway_admin::model::PageSize::new(query.page_size)
                    .map_err(|_| invalid())?,
                search: None,
                enabled: None,
            },
        )
        .await
        .map_err(map_admin_error)?;
    encode(&resources::GroupPage {
        total: page.total,
        items: page
            .items
            .into_iter()
            .map(|group| resources::Group {
                id: group.id.as_str().to_owned(),
                name: group.name,
                enabled: group.enabled,
                capacity: resources::GroupCapacity {
                    used_slots: group.capacity.used_slots,
                    total_slots: group.capacity.total_slots,
                },
            })
            .collect(),
    })
}
