//! 插件发布代次、能力执行与生命周期的集成测试入口

mod authentication;
mod change;
mod configuration;
mod data;
mod diagnostics;
mod instance;
mod maintenance;
mod management;
mod observer;
mod policy;
mod private_state;
mod runtime;
mod set;
mod snapshot;
mod upstream_adapter;

use gateway_admin::{
    model::{
        Revision,
        plugins::instances::{PluginInstance, PluginInstanceSnapshot},
    },
    ports::plugins::PluginPackageInspector,
};
use gateway_plugin_runtime::{
    PackageInspector, PackageLimits, PluginRestartCircuitConfig, PluginRuntime,
    PluginRuntimeConfig, RpcLimits,
};
use gateway_plugin_sdk::{Capability, Contributions, Stage};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::support::{contribution, provider::ProviderPorts, store::Store};

pub(crate) use data::single_proxy_resolution;

async fn setup() -> (tempfile::TempDir, Arc<Store>, PluginRuntime) {
    setup_with_contributions(Contributions::new()).await
}

pub(crate) fn provider_config(base_url: &str) -> Value {
    json!({
        "provider_id": "p-team-a",
        "provider_registration": {
            "provider_id": "p-team-a",
            "display_name": "Team A",
            "upstream": {
                "base_url": base_url,
                "paths": [{"path": "/generate", "purpose": "inference"}],
                "transport": "http_json"
            },
            "authentication_kinds": ["bearer"],
            "protocol": "openai",
            "models": [{
                "id": "chat",
                "upstream_model": "chat-v2",
                "account_ids": [],
                "operations": ["generate"],
                "features": ["tools"],
                "presentation": {"display_name":"Team Chat"},
                "price": {"kind":"tokens", "input_per_million": "1", "output_per_million": "2"}
            }]
        },
        "management_registration": {"routes":[{
            "method":"GET","path":"facts","request_content_types":[],
            "response_content_types":["application/json"]
        }]}
    })
}

pub(crate) async fn setup_provider(
    configuration: Value,
) -> (
    tempfile::TempDir,
    Arc<Store>,
    PluginRuntime,
    Arc<ProviderPorts>,
) {
    setup_provider_pool(configuration, 1).await
}

pub(crate) async fn setup_provider_pool(
    mut configuration: Value,
    size: usize,
) -> (
    tempfile::TempDir,
    Arc<Store>,
    PluginRuntime,
    Arc<ProviderPorts>,
) {
    let (cache, store, runtime) = setup_with_contributions(Contributions::from([
        contribution(
            Capability::Provider,
            vec![Stage::Registration],
            vec![],
            vec![],
        ),
        contribution(
            Capability::Management,
            vec![Stage::Management],
            vec![],
            vec![],
        ),
    ]))
    .await;
    let ports = Arc::new(ProviderPorts::new(size, Arc::clone(&store)));
    configuration["provider_account_ids"] = ports
        .accounts
        .lock()
        .unwrap()
        .iter()
        .map(|account| Value::String(account.account_id.clone()))
        .collect();
    store.snapshot.lock().unwrap().instances[0].configuration = configuration;
    let runtime = runtime.with_provider_ports(
        ports.clone(),
        ports.clone(),
        ports.clone(),
        Default::default(),
    );
    let resources: Arc<dyn gateway_admin::ports::plugin_resources::PluginResourceAccess> =
        ports.clone();
    runtime.bind_resource_ports(&resources).unwrap();
    (cache, store, runtime, ports)
}

pub(crate) async fn setup_with_contributions(
    contributes: Contributions,
) -> (tempfile::TempDir, Arc<Store>, PluginRuntime) {
    setup_with_contributions_and_restart_circuit(contributes, Default::default()).await
}

async fn setup_with_restart_circuit(
    restart_circuit: PluginRestartCircuitConfig,
) -> (tempfile::TempDir, Arc<Store>, PluginRuntime) {
    setup_with_contributions_and_restart_circuit(Contributions::new(), restart_circuit).await
}

async fn setup_with_contributions_and_restart_circuit(
    contributes: Contributions,
    restart_circuit: PluginRestartCircuitConfig,
) -> (tempfile::TempDir, Arc<Store>, PluginRuntime) {
    setup_with_limits(contributes, restart_circuit, RpcLimits::default()).await
}

async fn setup_with_limits(
    contributes: Contributions,
    restart_circuit: PluginRestartCircuitConfig,
    rpc_limits: RpcLimits,
) -> (tempfile::TempDir, Arc<Store>, PluginRuntime) {
    let artifact = PackageInspector::new(PackageLimits::default(), "1.0.0".parse().unwrap())
        .inspect(
            crate::support::package_with_contributions(crate::support::worker(), contributes),
            None,
        )
        .await
        .unwrap();
    setup_with_artifact(artifact, restart_circuit, rpc_limits)
}

pub(crate) fn setup_with_artifact(
    artifact: gateway_admin::model::plugins::InspectedPluginArtifact,
    restart_circuit: PluginRestartCircuitConfig,
    rpc_limits: RpcLimits,
) -> (tempfile::TempDir, Arc<Store>, PluginRuntime) {
    let cache = tempfile::tempdir().unwrap();
    let instance = PluginInstance {
        id: "instance-one".into(),
        name: "Example".into(),
        artifact_sha256: artifact.metadata.sha256.clone(),
        enabled: true,
        trusted_process: true,
        configuration: serde_json::json!({}),
        secrets: BTreeMap::new(),

        bindings: vec![],
        revision: Revision::new(1).unwrap(),
    };
    let store = Arc::new(Store {
        artifacts: BTreeMap::from([(artifact.metadata.sha256.clone(), artifact)]),
        snapshot: Mutex::new(PluginInstanceSnapshot {
            config_revision: Revision::new(1).unwrap(),
            instances: vec![instance],
        }),
    });
    let runtime = PluginRuntime::new(
        store.clone(),
        store.clone(),
        PluginRuntimeConfig {
            shared_calls: true,
            cache_directory: cache.path().to_owned(),
            host_version: "1.0.0".parse().unwrap(),
            package_limits: PackageLimits::default(),
            rpc_limits,
            restart_circuit,
        },
        Arc::new(gateway_host::outbound::HttpClient::new().unwrap()),
        Arc::new(gateway_host::process::ProcessSupervisor::new(
            std::num::NonZeroUsize::new(128).unwrap(),
        )),
    );
    (cache, store, runtime)
}

async fn wait_until_empty(cache: &std::path::Path) {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if std::fs::read_dir(cache).unwrap().next().is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

async fn wait_until_unready(reference: &gateway_core::routing::extensions::ExtensionSetReference) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while reference.is_ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("worker exit observed");
}
