//! 校验插件命令行注册声明并准备可执行命令

use super::PluginCommand;
use crate::{RpcSession, callback::PluginCallbacks};
use gateway_admin::model::{AdminError, plugins::instances::PluginInstance, problem::RuntimeError};
use gateway_plugin_sdk::{Capability, Manifest, Stage, call::management::CommandRegistration};
use std::sync::Arc;

const MAXIMUM_COMMANDS: usize = 32;
const MAXIMUM_PARAMETERS: usize = 64;

pub(crate) async fn prepare(
    instance: &PluginInstance,
    manifest: &Manifest,
    session: Arc<RpcSession>,
    callbacks: Arc<PluginCallbacks>,
) -> Result<Vec<Arc<PluginCommand>>, AdminError> {
    let Some(declaration) = manifest.contributes.get(&Capability::CommandLine) else {
        return Ok(Vec::new());
    };
    if declaration.stages != [Stage::CommandLine] {
        return Err(RuntimeError::CommandStageRequired.into());
    }
    let registration: CommandRegistration = crate::adapter::read_registration(
        &session,
        gateway_plugin_sdk::client::methods::COMMAND_LINE_REGISTER.name(),
        Capability::CommandLine,
    )
    .await?;
    if registration.commands.len() > MAXIMUM_COMMANDS {
        return Err(RuntimeError::CommandLimit {
            limit: MAXIMUM_COMMANDS,
        }
        .into());
    }
    registration
        .commands
        .into_iter()
        .map(|descriptor| {
            if descriptor.parameters.len() > MAXIMUM_PARAMETERS {
                return Err(RuntimeError::CommandParameterLimit {
                    limit: MAXIMUM_PARAMETERS,
                }
                .into());
            }
            Ok(Arc::new(PluginCommand {
                instance_id: instance.id.clone(),
                artifact_sha256: instance.artifact_sha256.clone(),
                revision: instance.revision,
                descriptor,
                session: session.clone(),
                callbacks: callbacks.clone(),
            }))
        })
        .collect()
}
