//! 画像配置、已冻结的出站身份与发布资料的本地解析入口

pub(crate) mod archive;
pub(crate) mod artifact;
pub(crate) mod installer;
pub(crate) mod release;
pub(crate) mod selection;
pub(crate) mod verification;
mod view;
use gateway_admin::ports::provider::ProviderAdminError;
use gateway_core::account::OpaqueProviderData;
pub(crate) use release::{ReleaseService, ReleaseTask};
pub(crate) use selection::{
    ClientKind, ClientProfile, Platform, RequestProfileSelection, Selection, VersionMode, object,
};
pub(crate) use view::{dashboard, options, preview};

pub(crate) fn resolve(
    configuration: &OpaqueProviderData,
    releases: &ReleaseService,
) -> Result<ClientProfile, ProviderAdminError> {
    match RequestProfileSelection::parse(configuration)? {
        RequestProfileSelection::Preset(selection) => {
            Ok(releases.snapshot(selection.target()).profile(&selection))
        }
        RequestProfileSelection::Passthrough { system_prompt } => {
            let mut profile = default_profile(releases);
            profile.passthrough = true;
            if let Some(prompt) = system_prompt {
                profile.system_prompt = prompt;
            }
            Ok(profile)
        }
    }
}
pub(crate) fn default_profile(releases: &ReleaseService) -> ClientProfile {
    let selection = Selection::default();
    releases.snapshot(selection.target()).profile(&selection)
}
