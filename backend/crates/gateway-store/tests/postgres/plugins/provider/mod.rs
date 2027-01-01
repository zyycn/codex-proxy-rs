//! 插件平台持久化测试通过真实制品和实例建立访问身份

mod accounts;
mod bindings;
mod catalog;
mod credential;
mod execution;
mod impact;
mod lifecycle;
mod schedules;

use super::{
    super::TestDatabase,
    artifacts::{artifact, context, initialize_revision},
};
use gateway_admin::{
    model::{
        Revision,
        plugin_provider::{ProviderAccount, SaveProviderAccount},
        plugin_resources::PluginResourceOwner,
        plugins::{PluginSource, instances::PluginInstance},
    },
    ports::{plugin_resources::PluginResourceStore, plugins::PluginStore},
};
use gateway_store::postgres::PgPluginStore;
use uuid::Uuid;

fn create_account(resource: &str) -> SaveProviderAccount {
    SaveProviderAccount {
        resource_key: resource.into(),
        name: resource.into(),
        enabled: true,
        authentication_kind: "x-api-key".into(),
        max_concurrency: 0,
        requests_per_minute: 120,
        proxy_id: None,
        expires_at_ms: None,
        unavailable_until_ms: None,
        expected_revision: None,
        credential: Some(
            serde_json::json!({
                "schema_version": 34,
                "material": {"session":Uuid::new_v4().to_string(),"options":["custom",null,5]}
            })
            .to_string()
            .into(),
        ),
    }
}

struct Fixture {
    db: TestDatabase,
    store: PgPluginStore,
    instance: PluginInstance,
    owner: PluginResourceOwner,
}

fn instance(digest: &str, provider: &str) -> PluginInstance {
    PluginInstance {
        id: Uuid::now_v7().to_string(),
        name: provider.into(),
        artifact_sha256: digest.into(),
        enabled: true,
        trusted_process: true,
        configuration: serde_json::json!({"provider_id":provider,"base_url":"https://example.com"}),
        secrets: Default::default(),
        bindings: vec![],
        revision: Revision::new(1).unwrap(),
    }
}

fn owner(instance: &PluginInstance) -> PluginResourceOwner {
    PluginResourceOwner {
        instance_id: instance.id.clone(),
        artifact_sha256: instance.artifact_sha256.clone(),
        revision: instance.revision,
    }
}

impl Fixture {
    async fn new(label: &str) -> Option<Self> {
        let db = TestDatabase::create(label).await?;
        Some(Self::install(db).await)
    }

    async fn install(db: TestDatabase) -> Self {
        initialize_revision(&db).await;
        let store = PgPluginStore::new(db.pool.clone());
        let mut package = artifact('a', &["linux-x86_64"]);
        let mut capability = package.metadata.contributes.remove("middleware").unwrap();
        capability.id = "test.example.provider".into();
        capability.stages.clear();
        package
            .metadata
            .contributes
            .insert("provider".into(), capability);
        let digest = package.metadata.sha256.clone();
        store
            .install_artifact(package, PluginSource::Upload, &context())
            .await
            .unwrap();
        let trusted = store.accept_artifact(&digest, &context()).await.unwrap();
        let instance = store
            .save_instance(
                instance(&digest, "p-test"),
                trusted.config_revision,
                &context(),
            )
            .await
            .unwrap()
            .instance;
        let owner = owner(&instance);
        Self {
            db,
            store,
            instance,
            owner,
        }
    }

    async fn account(&self, resource: &str) -> ProviderAccount {
        self.store
            .save_provider_account(&self.owner, create_account(resource), &context())
            .await
            .unwrap()
            .value
    }
}
