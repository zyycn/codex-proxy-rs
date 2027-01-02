//! 用当前 bench 可执行文件组装临时平台包，交给 Runtime 完成校验、解包和握手

use std::{num::NonZeroUsize, path::Path, sync::Arc};

use anyhow::Result;
use flate2::{Compression, write::GzEncoder};
use futures::future::BoxFuture;
use gateway_host::process::ProcessSupervisor;
use gateway_plugin_runtime::{
    CallbackHandler, PackageLimits, RpcLimits, RpcReply, RpcSession, ValidatedPackage,
};
use gateway_plugin_sdk::{
    CallContext, Capability, ErrorCode, Handshake, MANIFEST_VERSION, Manifest, PROTOCOL_VERSION,
    Package, PackageTarget, PluginFault,
    call::middleware::{
        MiddlewareNextRequest, MiddlewareNextResponse, MiddlewareRequestBody, NEXT_METHOD,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(super) const WORKER: &str = "stdio-worker";

fn package() -> Result<Arc<ValidatedPackage>> {
    let binary = std::fs::read(std::env::current_exe()?)?;
    let author = json!({
        "manifestVersion": MANIFEST_VERSION,
        "publisher": "codex-proxy", "name": "stdio", "displayName": "stdio",
        "version": "1.0.0", "description": "stdio benchmark", "license": "Apache-2.0",
        "engines": {"codex-proxy-rs": ">=3.71.0, <4.0.0"},
        "main": format!("bin/{WORKER}"),
        "runtime": "trustedProcess",
        "contributes": {"middleware": {
            "version": Capability::Middleware.contract_versions()[0],
            "stages": ["request"], "inputFormats": ["openai"], "outputFormats": ["openai"]
        }}
    });
    let mut manifest = Manifest::from_author_slice(&serde_json::to_vec(&author)?)?;
    manifest.package = Some(Package {
        protocol_version: PROTOCOL_VERSION,
        target: PackageTarget {
            os: std::env::consts::OS.to_owned(),
            architecture: std::env::consts::ARCH.to_owned(),
        },
        files: [(manifest.main.clone(), hex::encode(Sha256::digest(&binary)))].into(),
    });
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, bytes) in [
        ("plugin.json", serde_json::to_vec(&manifest)?),
        (manifest.main.as_str(), binary),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o700);
        header.set_cksum();
        archive.append_data(&mut header, path, bytes.as_slice())?;
    }
    let data = archive.into_inner()?.finish()?;
    Ok(Arc::new(ValidatedPackage::read(
        data.into(),
        None,
        PackageLimits::default(),
    )?))
}

pub(super) async fn start(cache: &Path, limits: RpcLimits) -> Result<Arc<RpcSession>> {
    let package = package()?;
    let handshake = Handshake {
        protocol_version: PROTOCOL_VERSION,
        artifact_sha256: package.digest().into(),
        plugin_id: package.manifest().plugin_id()?,
        instance_id: "stdio-bench".into(),
        generation: 1,
        incarnation: uuid::Uuid::new_v4().to_string(),
        configuration: json!({}),
        contributes: package.manifest().contributes.clone(),
    };
    let prepared = Arc::new(package.prepare(cache)?);
    let processes = ProcessSupervisor::new(NonZeroUsize::MIN);
    Ok(Arc::new(
        RpcSession::start(prepared, handshake, limits, &processes, Arc::new(Next)).await?,
    ))
}

struct Next;

impl CallbackHandler for Next {
    fn call(
        &self,
        _: CallContext,
        method: String,
        params: Value,
        payload: Vec<u8>,
    ) -> BoxFuture<'_, Result<RpcReply, PluginFault>> {
        Box::pin(async move {
            let preserve = serde_json::from_value::<MiddlewareNextRequest>(params)
                .is_ok_and(|next| next.body == MiddlewareRequestBody::Preserve);
            if method != NEXT_METHOD || !payload.is_empty() || !preserve {
                return Err(PluginFault::new(
                    ErrorCode::InvalidInput,
                    "expected preserved request",
                ));
            }
            let response = MiddlewareNextResponse {
                response: "bench".into(),
                metadata: None,
                protocol: "openai".into(),
                status: 200,
                headers: Vec::new(),
                body: None,
            };
            Ok(RpcReply {
                result: serde_json::to_value(response).expect("可序列化的固定响应"),
                payload: Vec::new(),
            })
        })
    }
}
