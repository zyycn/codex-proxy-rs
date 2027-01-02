//! 生成内存配置事实和多实例目录，由 Core 重新编译账号权限与平台索引。

use std::{collections::BTreeMap, sync::Arc};

use futures::future::BoxFuture;
use gateway_core::{
    account::{
        AccountCandidate, AccountRuntimeSignals, CredentialRevision, CredentialState,
        ProviderAccount, ProviderAccountId, QuotaState,
    },
    engine::provider::{Provider, ProviderRegistry},
    operation::OperationKind,
    policy::{ClientApiKeyId, PlaintextClientApiKey, RateLimits},
    routing::{
        ConfigRevision, ContributedModel, ContributedProvider, ModelCapabilities,
        ModelPresentation, ProviderKind, PublicModelId, UpstreamModelId,
        extensions::{
            ExtensionPreparationError, ExtensionPreparationPort, ExtensionSetId, ExtensionSetLease,
            ExtensionSetReference,
        },
        snapshot::{
            RuntimeSnapshotCompiler, SnapshotClientPolicyFacts, SnapshotFacts,
            SnapshotProviderAccountFacts, SnapshotStoreError, SnapshotStorePort,
        },
    },
    settings::SettingsValues,
};

use super::execution::LocalProvider;

pub const ALIAS: &str = "bench-alias";
pub const NATIVE_MODEL: &str = "bench-native";
pub const KEY: &str = "synthetic-benchmark-key";

#[derive(Clone, Copy)]
pub struct Dataset {
    pub name: &'static str,
    accounts: u32,
    models: u32,
}

pub const SIZES: [Dataset; 4] = [
    Dataset {
        name: "small",
        accounts: 10,
        models: 20,
    },
    Dataset {
        name: "medium",
        accounts: 100,
        models: 1_000,
    },
    Dataset {
        name: "large",
        accounts: 1_000,
        models: 5_000,
    },
    Dataset {
        name: "extreme",
        accounts: 10_000,
        models: 10_000,
    },
];

pub struct Fixture {
    pub compiler: RuntimeSnapshotCompiler,
    pub providers: ProviderRegistry,
    pub accounts: Arc<[AccountCandidate]>,
    pub platform: ProviderKind,
}

pub fn capabilities() -> ModelCapabilities {
    ModelCapabilities::new([OperationKind::Generate].into(), Some(16_000))
}

impl Dataset {
    pub fn build(self) -> Fixture {
        // 留一个内置模型执行整条请求。其余模型按实例分配，短名只在实例内唯一。
        let platforms = (self.models - 1).div_ceil(128).max(2);
        let mut facts = Vec::new();
        let mut catalog = Catalog::default();
        for index in 0..platforms {
            let owner = format!("instance-{index}");
            let provider = ProviderKind::new(format!("p-bench-{index}")).unwrap();
            let account = ProviderAccountId::new(format!("acct_platform_{index}")).unwrap();
            facts.push(
                SnapshotProviderAccountFacts::new(account.clone(), provider.as_str())
                    .with_authentication_kind("bench-auth".into()),
            );
            let accounts = Arc::new([account].into());
            let mut models = BTreeMap::new();
            for n in (index..self.models - 1).step_by(platforms as usize) {
                let short = format!("chat-{}", n / platforms);
                let id = PublicModelId::new(format!("{provider}/{short}")).unwrap();
                models.insert(id.clone(), UpstreamModelId::new(short).unwrap());
                catalog.models.push(ContributedModel {
                    owner: owner.clone(),
                    protocol: "openai".into(),
                    id,
                    provider: provider.clone(),
                    accounts: Arc::clone(&accounts),
                    capabilities: capabilities(),
                    presentation: ModelPresentation::new(None, None),
                });
            }
            catalog.providers.push(ContributedProvider {
                owner,
                provider,
                plugin_id: "bench".into(),
                models,
            });
        }
        let target = catalog.models.last().unwrap();
        let platform = target.provider.clone();
        let aliases = [(ALIAS.to_owned(), target.id.as_str().to_owned())].into();
        let accounts: Arc<[_]> = (0..self.accounts - platforms)
            .map(|i| {
                let id = ProviderAccountId::new(format!("acct_native_{i}")).unwrap();
                facts.push(
                    SnapshotProviderAccountFacts::new(id.clone(), "openai")
                        .with_authentication_kind("oauth".into()),
                );
                candidate(i, id)
            })
            .collect();
        let providers = ProviderRegistry::new([
            Arc::new(LocalProvider(Arc::clone(&accounts))) as Arc<dyn Provider>
        ])
        .unwrap();
        let key = SnapshotClientPolicyFacts::new(
            ClientApiKeyId::new("key_benchmark").unwrap(),
            PlaintextClientApiKey::new(KEY).unwrap(),
            vec![],
            RateLimits::unlimited(),
        );
        let revision = ConfigRevision::new(1).unwrap();
        let store = Facts(SnapshotFacts::new(
            revision,
            revision,
            SettingsValues::new(4, "smart", aliases, None, None),
            vec![key],
            vec![],
            facts,
            vec![],
        ));
        let compiler = RuntimeSnapshotCompiler::new(Arc::new(store), Arc::new(providers.clone()))
            .with_extensions(Arc::new(Preparation(Arc::new(catalog))));
        Fixture {
            compiler,
            providers,
            accounts,
            platform,
        }
    }
}

fn candidate(i: u32, id: ProviderAccountId) -> AccountCandidate {
    let account = ProviderAccount::new(
        id,
        ProviderKind::new("openai").unwrap(),
        format!("account-{i}"),
        None,
        "oauth".into(),
        CredentialRevision::new(1).unwrap(),
        None,
    )
    .with_account_facts(
        true,
        CredentialState::Ready,
        QuotaState::unknown(),
        None,
        None,
    );
    AccountCandidate {
        account,
        inherited_concurrency: None,
        planned_weekly_reset: None,
        signals: AccountRuntimeSignals {
            in_flight: i % 5,
            recent_requests: u64::from(i % 41),
            last_started_at: None,
            quota_reset_at: None,
            shift_usage: None,
            quota_reset_windows: None,
            quota_remaining_rank: Some(10_000 - u64::from(i * 43 % 9_900)),
            cooldown: None,
            failure_rate_basis_points: Some((i % 73) as u16),
            first_output_latency_ms: Some(100 + u64::from(i * 17 % 1_000)),
        },
    }
}

struct Facts(SnapshotFacts);

impl SnapshotStorePort for Facts {
    fn load_snapshot_facts(&self) -> BoxFuture<'_, Result<SnapshotFacts, SnapshotStoreError>> {
        Box::pin(async { Ok(self.0.clone()) })
    }

    fn current_config_revision(&self) -> BoxFuture<'_, Result<ConfigRevision, SnapshotStoreError>> {
        Box::pin(async { Ok(self.0.config_revision()) })
    }
}

#[derive(Default)]
struct Catalog {
    providers: Vec<ContributedProvider>,
    models: Vec<ContributedModel>,
}

impl ExtensionSetLease for Catalog {
    fn is_ready(&self) -> bool {
        true
    }
    fn providers(&self) -> &[ContributedProvider] {
        &self.providers
    }
    fn models(&self) -> &[ContributedModel] {
        &self.models
    }
}

struct Preparation(Arc<Catalog>);

impl ExtensionPreparationPort for Preparation {
    fn prepare(
        &self,
        _: ConfigRevision,
    ) -> BoxFuture<'_, Result<ExtensionSetReference, ExtensionPreparationError>> {
        Box::pin(async {
            Ok(ExtensionSetReference::new(
                ExtensionSetId::new("core-benchmark".into()).unwrap(),
                self.0.clone(),
            ))
        })
    }
}
