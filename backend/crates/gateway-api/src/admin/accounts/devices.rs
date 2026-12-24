//! 登录设备的管理端协议与安全展示投影

use super::*;
use crate::{SessionState, time::TimePresenter};
use gateway_admin::model::account_devices::{AccountDevices, DeviceSignOut, DeviceSignOutResult};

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
    problem: Option<ProblemView>,
}

#[derive(Serialize)]
struct ProblemView {
    code: &'static str,
    message: &'static str,
}

impl From<DeviceSignOutResult> for SignOutView {
    fn from(value: DeviceSignOutResult) -> Self {
        Self {
            completed: value.completed,
            all_requested: value.all_requested,
            problem: value.problem.map(|problem| ProblemView {
                code: problem.code,
                message: problem.message,
            }),
        }
    }
}

async fn list<S: SessionState>(
    _auth: AdminAuth,
    State(state): State<S>,
    AdminQuery(query): AdminQuery<AccountIdQuery>,
) -> Result<impl IntoResponse, AdminError> {
    let id = query.into_id().map_err(map_wire_error)?;
    let services = state.admin_services();
    let devices = services
        .accounts()
        .devices(&id)
        .await
        .map_err(map_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(DevicesView::from((
            devices,
            TimePresenter::new(services.timezone()),
        ))),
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
    .into_id()
    .map_err(map_wire_error)?;
    let valid_hash =
        |value: &str| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !valid_hash(&input.version) {
        return Err(AdminError::bad_request("请重新打开登录设备后再操作"));
    }
    let operation = match input.operation {
        SignOutScope::One { device_id } if valid_hash(&device_id) => DeviceSignOut::One(device_id),
        SignOutScope::All { confirmed: true } => DeviceSignOut::All,
        _ => {
            return Err(AdminError::bad_request(
                "设备操作参数无效或尚未确认登出全部设备",
            ));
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
        .await
        .map_err(map_service_error)?;
    Ok(AdminResponse::new(
        StatusCode::OK,
        AdminEnvelope::ok(SignOutView::from(result)),
    ))
}
