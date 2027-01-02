//! 登录设备的管理端协议与安全展示投影

use super::*;
use crate::{SessionState, time::TimePresenter};
use gateway_admin::model::account_devices::{AccountDevices, DeviceSignOut, DeviceSignOutResult};
use gateway_admin::model::problem::{InputError, Problem};

pub(super) fn router<S: SessionState + Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/api/admin/accounts/devices", get(list::<S>))
        .route("/api/admin/accounts/devices/sign-out", post(sign_out::<S>))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DevicesView {
    version: String,
    devices: Vec<DeviceView>,
    checked_at: DateTime<Utc>,
    checked_at_display: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceView {
    id: String,
    name: String,
    platform: String,
    apps: Vec<String>,
    current: bool,
    credential_session: bool,
    trusted: bool,
    can_sign_out: bool,
    location: String,
    signed_in_at: Option<DateTime<Utc>>,
    signed_in_at_display: Option<String>,
}

impl From<(AccountDevices, TimePresenter)> for DevicesView {
    fn from((value, time): (AccountDevices, TimePresenter)) -> Self {
        Self {
            version: value.version,
            checked_at: value.checked_at,
            checked_at_display: time.datetime(&value.checked_at),
            devices: value
                .devices
                .into_iter()
                .map(|device| DeviceView {
                    id: device.id,
                    name: device.name,
                    platform: device.platform,
                    apps: device.apps,
                    current: device.current,
                    credential_session: device.credential_session,
                    trusted: device.trusted,
                    can_sign_out: device.can_sign_out,
                    location: device.location,
                    signed_in_at_display: device
                        .signed_in_at
                        .as_ref()
                        .map(|value| time.datetime(value)),
                    signed_in_at: device.signed_in_at,
                })
                .collect(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "scope", rename_all = "camelCase", deny_unknown_fields)]
enum SignOutScope {
    One {
        #[serde(rename = "deviceId")]
        device_id: String,
    },
    All {
        confirmed: bool,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignOutRequest {
    account_id: String,
    version: String,
    #[serde(flatten)]
    operation: SignOutScope,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SignOutView {
    completed: usize,
    all_requested: bool,
    problem: Option<Problem>,
}

impl From<DeviceSignOutResult> for SignOutView {
    fn from(value: DeviceSignOutResult) -> Self {
        Self {
            completed: value.completed,
            all_requested: value.all_requested,
            problem: value
                .problem
                .map(|error| gateway_admin::model::AdminError::from(error).into_problem()),
        }
    }
}

async fn list<S: SessionState>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountIdQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let id = query.into_id()?;
    let services = state.admin_services();
    let devices = services.accounts().devices(&id).await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        DevicesView::from((devices, TimePresenter::new(services.timezone()))),
    ))
}

async fn sign_out<S: SessionState>(
    auth: AdminAuth,
    State(state): State<S>,
    AdminJson(input): AdminJson<SignOutRequest>,
) -> Result<impl IntoResponse, AdminError> {
    let id = AccountIdQuery {
        account_id: input.account_id,
    }
    .into_id()?;
    let valid_hash =
        |value: &str| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !valid_hash(&input.version) {
        return Err(InputError::DeviceVersionInvalid.into());
    }
    let operation = match input.operation {
        SignOutScope::One { device_id } if valid_hash(&device_id) => DeviceSignOut::One(device_id),
        SignOutScope::All { confirmed: true } => DeviceSignOut::All,
        SignOutScope::One { .. } => return Err(AdminError::invalid_field("deviceId")),
        SignOutScope::All { confirmed: false } => {
            return Err(InputError::SignOutConfirmationRequired.into());
        }
    };
    let result = state
        .admin_services()
        .accounts()
        .sign_out_devices(
            &auth.context().mutation_context(),
            &id,
            &input.version,
            operation,
        )
        .await?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        SignOutView::from(result),
    ))
}
