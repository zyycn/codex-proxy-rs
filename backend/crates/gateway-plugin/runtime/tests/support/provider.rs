//! 独立 Provider 测试的受控账号、授权、凭据及调度端口

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use futures::future::BoxFuture;
use gateway_admin::{
    model::{
        AdminError, AdminErrorKind, MutationContext,
        account_groups::CreateAccountGroup,
        plugin_provider::{
            ChangeProviderGroups, DeleteProviderAccount, EndpointAccountBinding, ProviderAccount,
            ProviderCatalog, ProviderCredential, ProviderCredentialRequest, ProviderExecutionCheck,
            ProviderGroup, PublishProviderModels, SaveProviderAccount,
        },
        plugin_resources::{
            GroupMembersChange, GroupMembersChanged, ManagedKeyConfig, ManagedResource,
            PluginResourceOwner,
        },
    },
    ports::{plugin_resources::PluginResourceAccess, plugins::PluginStore},
};
use gateway_core::{
    account::{AccountRuntimeSignals, CredentialRevision, ProviderAccountId},
    policy::ClientApiKeyId,
    provider_ports::{
        ProviderAccountAdmission, ProviderConcurrencyPool, ProviderCooldown, ProviderCooldownPort,
        ProviderCooldownScope, ProviderLeaseAcquisition, ProviderLeaseGuard, ProviderLeasePort,
        ProviderLeaseRequest, ProviderResourceStore, ProviderSchedulingState,
        ProviderScopedCooldown, ProviderSessionAffinityKey, ProviderSessionAffinityPort,
        ProviderSessionAlias, ProviderSessionBinding, ProviderStoreError,
    },
    routing::ProviderKind,
};

pub const ACCOUNT_ID: &str = "acct_one";
pub const GROUP_ID: &str = "grp_11111111111111111111111111111111";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingCall {
    Lookup,
    Bind(u64),
    Release,
}

struct TaskBinding {
    account: EndpointAccountBinding,
    expires_at: u64,
}

#[derive(Default)]
struct TaskBindings {
    now: u64,
    entries: BTreeMap<(String, String, String), TaskBinding>,
    calls: Vec<BindingCall>,
}

fn task_key(owner: &PluginResourceOwner, key_id: &str, task: &str) -> (String, String, String) {
    (
        owner.instance_id.clone(),
        key_id.to_owned(),
        task.to_owned(),
    )
}

pub struct ProviderPorts {
    store: Arc<super::store::Store>,
    pub accounts: Mutex<Vec<ProviderAccount>>,
    pub account_reads: AtomicUsize,
    pub lease_batches: Mutex<Vec<usize>>,
    pub checks: Mutex<Vec<ProviderExecutionCheck>>,
    pub binding_failure: Mutex<Option<AdminErrorKind>>,
    pub authorization_failure: Mutex<Option<AdminErrorKind>>,
    pub credential_reads: AtomicUsize,
    leases: BTreeMap<ProviderAccountId, Arc<AtomicU32>>,
    cooldowns: Mutex<BTreeMap<ProviderAccountId, ProviderCooldown>>,
    bindings: Mutex<TaskBindings>,
}

impl ProviderPorts {
    pub fn new(size: usize, store: Arc<super::store::Store>) -> Self {
        let accounts: Vec<_> = (1..=size)
            .map(|index| ProviderAccount {
                account_id: if index == 1 {
                    ACCOUNT_ID.into()
                } else {
                    format!("acct_{index:03}")
                },
                resource_key: format!("key-{index}"),
                name: format!("Account {index}"),
                enabled: true,
                authentication_kind: "bearer".into(),
                credential_revision: 1,
                revision: 1,
                group_ids: vec![GROUP_ID.into()],
                max_concurrency: 1,
                requests_per_minute: 0,
                proxy_id: None,
                expires_at_ms: None,
                unavailable_until_ms: None,
            })
            .collect();
        let leases = accounts
            .iter()
            .map(|account| {
                (
                    ProviderAccountId::new(&account.account_id).unwrap(),
                    Arc::default(),
                )
            })
            .collect();
        Self {
            store,
            accounts: Mutex::new(accounts),
            account_reads: AtomicUsize::new(0),
            lease_batches: Mutex::default(),
            checks: Mutex::default(),
            binding_failure: Mutex::default(),
            authorization_failure: Mutex::default(),
            credential_reads: AtomicUsize::new(0),
            leases,
            cooldowns: Mutex::default(),
            bindings: Mutex::default(),
        }
    }

    pub fn active_leases(&self) -> usize {
        self.leases
            .values()
            .map(|count| count.load(Ordering::SeqCst) as usize)
            .sum()
    }

    pub fn binding_count(&self) -> usize {
        self.bindings.lock().unwrap().entries.len()
    }

    pub fn binding_calls(&self) -> Vec<BindingCall> {
        self.bindings.lock().unwrap().calls.clone()
    }

    pub fn advance_binding_time(&self, seconds: u64) {
        self.bindings.lock().unwrap().now += seconds;
    }

    async fn account_ids(&self, owner: &PluginResourceOwner) -> BTreeSet<String> {
        self.store
            .provider_snapshot(&owner.instance_id)
            .await
            .unwrap()
            .account_ids
            .into_iter()
            .collect()
    }
}

#[async_trait]
impl PluginResourceAccess for ProviderPorts {
    async fn endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
    ) -> Result<Option<EndpointAccountBinding>, AdminError> {
        let mut bindings = self.bindings.lock().unwrap();
        bindings.calls.push(BindingCall::Lookup);
        Ok(bindings
            .entries
            .get(&task_key(owner, key_id, task))
            .filter(|entry| entry.expires_at > bindings.now)
            .map(|entry| entry.account.clone()))
    }

    async fn bind_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        account_id: &str,
        ttl_seconds: u64,
    ) -> Result<(), AdminError> {
        assert!(self.account_ids(owner).await.contains(account_id));
        assert!((1..=u64::from(u32::MAX)).contains(&ttl_seconds));
        let key = task_key(owner, key_id, task);
        let mut bindings = self.bindings.lock().unwrap();
        bindings.calls.push(BindingCall::Bind(ttl_seconds));
        if let Some(kind) = *self.binding_failure.lock().unwrap() {
            return Err(AdminError::new(kind, "binding failed"));
        }
        if let Some(entry) = bindings
            .entries
            .get(&key)
            .filter(|entry| entry.expires_at > bindings.now)
        {
            if entry.account.account_id != account_id {
                return Err(AdminError::conflict("task belongs to another account"));
            }
            return Ok(());
        }
        let account = EndpointAccountBinding {
            account_id: account_id.to_owned(),
            version: i64::try_from(bindings.calls.len()).unwrap(),
        };
        let expires_at = bindings.now + ttl_seconds;
        bindings.entries.insert(
            key,
            TaskBinding {
                account,
                expires_at,
            },
        );
        Ok(())
    }

    async fn release_endpoint_account(
        &self,
        owner: &PluginResourceOwner,
        key_id: &str,
        task: &str,
        binding: &EndpointAccountBinding,
    ) -> Result<(), AdminError> {
        let key = task_key(owner, key_id, task);
        let mut bindings = self.bindings.lock().unwrap();
        bindings.calls.push(BindingCall::Release);
        if bindings
            .entries
            .get(&key)
            .is_some_and(|entry| entry.account == *binding)
        {
            bindings.entries.remove(&key);
        }
        Ok(())
    }

    async fn list_provider_accounts(
        &self,
        owner: &PluginResourceOwner,
    ) -> Result<Vec<ProviderAccount>, AdminError> {
        let owned = self.account_ids(owner).await;
        self.account_reads.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .accounts
            .lock()
            .unwrap()
            .iter()
            .filter(|account| owned.contains(&account.account_id))
            .cloned()
            .collect())
    }

    async fn list_provider_groups(
        &self,
        owner: &PluginResourceOwner,
    ) -> Result<Vec<ProviderGroup>, AdminError> {
        assert_eq!(owner.instance_id, "instance-one");
        Ok(vec![ProviderGroup {
            id: GROUP_ID.into(),
            name: "Team".into(),
            enabled: true,
            key_count: 1,
        }])
    }

    async fn provider_models(
        &self,
        owner: &PluginResourceOwner,
    ) -> Result<ProviderCatalog, AdminError> {
        Ok(self
            .store
            .provider_snapshot(&owner.instance_id)
            .await
            .unwrap()
            .catalog)
    }

    async fn provider_credential(
        &self,
        owner: &PluginResourceOwner,
        request: ProviderCredentialRequest,
    ) -> Result<ProviderCredential, AdminError> {
        self.credential_reads.fetch_add(1, Ordering::SeqCst);
        if !self.account_ids(owner).await.contains(&request.account_id)
            || !self.accounts.lock().unwrap().iter().any(|account| {
                request.account_id == account.account_id
                    && request.credential_revision == account.credential_revision
            })
        {
            return Err(AdminError::conflict("credential changed"));
        }
        Ok(
            r#"{"schema_version":1,"material":{"token":"provider-test-token"}}"#
                .to_owned()
                .into(),
        )
    }

    async fn authorize_provider_execution(
        &self,
        owner: &PluginResourceOwner,
        check: &ProviderExecutionCheck,
    ) -> Result<(), AdminError> {
        assert!(self.account_ids(owner).await.contains(&check.account_id));
        self.checks.lock().unwrap().push(check.clone());
        if let Some(kind) = *self.authorization_failure.lock().unwrap() {
            return Err(AdminError::new(kind, "provider authorization failed"));
        }
        let accounts = self.accounts.lock().unwrap();
        let account = accounts
            .iter()
            .find(|account| account.account_id == check.account_id)
            .ok_or_else(|| AdminError::conflict("provider account missing"))?;
        if !account.enabled
            || check.account_revision != account.revision
            || check.credential_revision != account.credential_revision
            || check.proxy_id != account.proxy_id
            || !check
                .group_ids
                .iter()
                .any(|group| account.group_ids.contains(group))
        {
            return Err(AdminError::conflict("provider access revoked"));
        }
        Ok(())
    }

    async fn save_provider_account(
        &self,
        _: &PluginResourceOwner,
        _: SaveProviderAccount,
        _: &MutationContext,
    ) -> Result<ProviderAccount, AdminError> {
        unreachable!()
    }
    async fn delete_provider_account(
        &self,
        _: &PluginResourceOwner,
        _: DeleteProviderAccount,
        _: &MutationContext,
    ) -> Result<(), AdminError> {
        unreachable!()
    }
    async fn change_provider_groups(
        &self,
        _: &PluginResourceOwner,
        _: ChangeProviderGroups,
        _: &MutationContext,
    ) -> Result<ProviderAccount, AdminError> {
        unreachable!()
    }
    async fn publish_provider_models(
        &self,
        _: &PluginResourceOwner,
        _: PublishProviderModels,
        _: &MutationContext,
    ) -> Result<ProviderCatalog, AdminError> {
        unreachable!()
    }
    async fn ensure_group(
        &self,
        _: &PluginResourceOwner,
        _: String,
        _: CreateAccountGroup,
        _: &MutationContext,
    ) -> Result<ManagedResource, AdminError> {
        unreachable!()
    }
    async fn ensure_key(
        &self,
        _: &PluginResourceOwner,
        _: String,
        _: Vec<String>,
        _: ManagedKeyConfig,
        _: &MutationContext,
    ) -> Result<ManagedResource, AdminError> {
        unreachable!()
    }
    async fn change_members(
        &self,
        _: &PluginResourceOwner,
        _: GroupMembersChange,
        _: &MutationContext,
    ) -> Result<GroupMembersChanged, AdminError> {
        unreachable!()
    }
}

struct Lease(Arc<AtomicU32>);

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ProviderLeaseGuard for Lease {
    fn release(self: Box<Self>) -> BoxFuture<'static, Result<(), ProviderStoreError>> {
        Box::pin(async move {
            drop(self);
            Ok(())
        })
    }
}

impl ProviderLeasePort for ProviderPorts {
    fn load_state<'a>(
        &'a self,
        _: &'a ClientApiKeyId,
        _: &'a ProviderKind,
        accounts: &'a [ProviderAccountId],
        _: ProviderConcurrencyPool,
    ) -> BoxFuture<'a, Result<ProviderSchedulingState, ProviderStoreError>> {
        Box::pin(async move {
            self.lease_batches.lock().unwrap().push(accounts.len());
            let mut signals = BTreeMap::new();
            for account in accounts {
                signals.insert(
                    account.clone(),
                    AccountRuntimeSignals {
                        in_flight: self.leases[account].load(Ordering::SeqCst),
                        recent_requests: 0,
                        last_started_at: None,
                        quota_reset_at: None,
                        shift_usage: None,
                        quota_reset_windows: None,
                        quota_remaining_rank: None,
                        cooldown: self
                            .cooldowns
                            .lock()
                            .unwrap()
                            .get(account)
                            .map(ProviderCooldown::scheduling_state),
                        failure_rate_basis_points: None,
                        first_output_latency_ms: None,
                    },
                );
            }
            Ok(ProviderSchedulingState::new(signals, 0))
        })
    }

    fn try_acquire(
        &self,
        request: ProviderLeaseRequest,
    ) -> BoxFuture<'_, Result<ProviderLeaseAcquisition, ProviderStoreError>> {
        Box::pin(async move {
            let ProviderLeaseRequest::Scheduling(request) = request else {
                unreachable!()
            };
            let count = &self.leases[request.account_id()];
            let limit = request.max_concurrent().limit();
            if count
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                    limit
                        .is_none_or(|max| count < max.get())
                        .then_some(count + 1)
                })
                .is_err()
            {
                return Ok(ProviderLeaseAcquisition::Busy { retry_after: None });
            }
            Ok(ProviderLeaseAcquisition::Acquired(Box::new(Lease(
                count.clone(),
            ))))
        })
    }
}

impl ProviderSessionAffinityPort for ProviderPorts {
    fn resources(&self) -> &dyn ProviderResourceStore {
        unreachable!()
    }

    fn load<'a>(
        &'a self,
        _: &'a ProviderKind,
        _: &'a ProviderSessionAffinityKey,
    ) -> BoxFuture<'a, Result<Option<ProviderSessionBinding>, ProviderStoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn round_robin_cursor<'a>(
        &'a self,
        _: &'a ProviderKind,
        _: &'a ClientApiKeyId,
    ) -> BoxFuture<'a, Result<u64, ProviderStoreError>> {
        Box::pin(async { Ok(0) })
    }

    fn admit_account<'a>(
        &'a self,
        _: &'a ProviderKind,
        _: ProviderAccountAdmission<'a>,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>> {
        Box::pin(async { Ok(true) })
    }

    fn load_alias<'a>(
        &'a self,
        _: &'a ProviderKind,
        _: &'a ProviderSessionAffinityKey,
    ) -> BoxFuture<'a, Result<Option<ProviderSessionAlias>, ProviderStoreError>> {
        unreachable!()
    }
    fn bind_alias<'a>(
        &'a self,
        _: &'a ProviderKind,
        _: &'a ProviderSessionAffinityKey,
        _: &'a ProviderSessionAlias,
        _: Duration,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>> {
        unreachable!()
    }
}

impl ProviderCooldownPort for ProviderPorts {
    fn put_if_later(
        &self,
        cooldown: ProviderCooldown,
    ) -> BoxFuture<'_, Result<bool, ProviderStoreError>> {
        Box::pin(async move {
            let mut active = self.cooldowns.lock().unwrap();
            if active
                .get(cooldown.account_id())
                .is_some_and(|old| old.until() >= cooldown.until())
            {
                return Ok(false);
            }
            active.insert(cooldown.account_id().clone(), cooldown);
            Ok(true)
        })
    }

    fn read<'a>(
        &'a self,
        account: &'a ProviderAccountId,
    ) -> BoxFuture<'a, Result<Option<ProviderCooldown>, ProviderStoreError>> {
        Box::pin(async move { Ok(self.cooldowns.lock().unwrap().get(account).cloned()) })
    }

    fn read_many<'a>(
        &'a self,
        accounts: &'a [ProviderAccountId],
    ) -> BoxFuture<'a, Vec<Result<Option<ProviderCooldown>, ProviderStoreError>>> {
        Box::pin(futures::future::join_all(
            accounts.iter().map(|id| self.read(id)),
        ))
    }

    fn clear_after_success<'a>(
        &'a self,
        account: &'a ProviderAccountId,
        through: CredentialRevision,
    ) -> BoxFuture<'a, Result<(), ProviderStoreError>> {
        Box::pin(async move {
            let mut active = self.cooldowns.lock().unwrap();
            if active
                .get(account)
                .is_some_and(|c| c.credential_revision() == through)
            {
                active.remove(account);
            }
            Ok(())
        })
    }

    fn clear<'a>(
        &'a self,
        _: &'a ProviderAccountId,
        _: CredentialRevision,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>> {
        unreachable!()
    }
    fn put_scoped_if_later(
        &self,
        _: ProviderScopedCooldown,
    ) -> BoxFuture<'_, Result<bool, ProviderStoreError>> {
        unreachable!()
    }
    fn read_scoped<'a>(
        &'a self,
        _: &'a ProviderAccountId,
        _: &'a ProviderCooldownScope,
    ) -> BoxFuture<'a, Result<Option<ProviderScopedCooldown>, ProviderStoreError>> {
        unreachable!()
    }
    fn read_scoped_many<'a>(
        &'a self,
        _: &'a [ProviderAccountId],
        _: &'a ProviderCooldownScope,
    ) -> BoxFuture<'a, Vec<Result<Option<ProviderScopedCooldown>, ProviderStoreError>>> {
        unreachable!()
    }
    fn clear_scoped<'a>(
        &'a self,
        _: &'a ProviderAccountId,
        _: &'a ProviderCooldownScope,
        _: CredentialRevision,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>> {
        unreachable!()
    }
    fn clear_all<'a>(
        &'a self,
        _: &'a ProviderAccountId,
    ) -> BoxFuture<'a, Result<bool, ProviderStoreError>> {
        unreachable!()
    }
}
