//! 官方设备响应的严格校验与去除会话标识后的展示投影

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use gateway_admin::model::account_devices::AccountDevice;
use gateway_admin::model::problem::ProviderError;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::collections::HashSet;

pub(super) struct ListedDevice {
    pub(super) view: AccountDevice,
    pub(super) session: String,
}

#[derive(Deserialize)]
struct Device {
    session_id: String,
    is_current_device: bool,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    device_model: Option<String>,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    is_trusted_device: bool,
    #[serde(default)]
    app_sessions: Vec<App>,
    last_signed_in_timestamp_second: Option<f64>,
    last_signed_in_city: Option<String>,
    last_signed_in_region_code: Option<String>,
    last_signed_in_country: Option<String>,
}

#[derive(Deserialize)]
struct App {
    client_type: Option<String>,
    client_name: Option<String>,
}

pub(super) fn parse_devices(
    body: &str,
    account: &str,
    token_session: Option<&str>,
) -> Result<Vec<ListedDevice>, ProviderError> {
    let value: Value = serde_json::from_str(body).map_err(|_| ProviderError::DeviceListInvalid)?;
    let object = value.as_object().ok_or(ProviderError::DeviceListInvalid)?;
    for key in [
        "has_more",
        "next_cursor",
        "cursor",
        "pagination",
        "next_page",
    ] {
        if object
            .get(key)
            .is_some_and(|value| !value.is_null() && value != false && value != "" && value != 0)
        {
            return Err(ProviderError::DeviceListInvalid);
        }
    }
    if object.get("show_session_manager") == Some(&Value::Bool(false)) {
        return Err(ProviderError::DeviceListUnavailable);
    }
    let rows: Vec<Device> = serde_json::from_value(
        object
            .get("devices")
            .cloned()
            .ok_or(ProviderError::DeviceListInvalid)?,
    )
    .map_err(|_| ProviderError::DeviceListInvalid)?;
    if rows.len() > 200 || rows.iter().filter(|row| row.is_current_device).count() > 1 {
        return Err(ProviderError::DeviceListInvalid);
    }
    let mut sessions = HashSet::new();
    rows.into_iter()
        .map(|row| {
            let session = row.session_id;
            if session.is_empty()
                || session.len() > 512
                || session.bytes().any(|byte| !(0x21..=0x7e).contains(&byte))
                || !sessions.insert(session.clone())
            {
                return Err(ProviderError::DeviceListInvalid);
            }
            let credential_session = token_session == Some(session.as_str());
            let id = hex::encode(Sha256::digest(format!(
                "account-device:{account}:{session}"
            )));
            let location = [
                row.last_signed_in_city,
                row.last_signed_in_region_code,
                row.last_signed_in_country,
            ]
            .iter()
            .filter_map(|text| text.as_deref())
            .map(label)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
            let signed_in_at = row
                .last_signed_in_timestamp_second
                .filter(|value| value.is_finite() && *value > 0.0)
                .and_then(|value| DateTime::<Utc>::from_timestamp(value as i64, 0));
            Ok(ListedDevice {
                view: AccountDevice {
                    id,
                    name: label(
                        row.display_name
                            .as_deref()
                            .filter(|text| !text.trim().is_empty())
                            .or(row.device_model.as_deref())
                            .unwrap_or_default(),
                    ),
                    platform: label(row.platform.as_deref().unwrap_or_default()),
                    apps: row
                        .app_sessions
                        .iter()
                        .filter(|app| app.client_type.as_deref() != Some("site"))
                        .filter_map(|app| app.client_name.as_deref())
                        .map(label)
                        .filter(|text| !text.is_empty())
                        .collect(),
                    current: row.is_current_device,
                    credential_session,
                    trusted: row.is_trusted_device,
                    can_sign_out: !row.is_current_device && !credential_session,
                    location,
                    signed_in_at,
                },
                session,
            })
        })
        .collect()
}

fn label(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(160)
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(super) fn token_session(token: &str) -> Option<String> {
    // 未验证 claims 只可增加保护，不能用于授权或替代上游当前设备标记
    let bytes = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    let payload: Value = serde_json::from_slice(&bytes).ok()?;
    payload
        .get("session_id")?
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}
