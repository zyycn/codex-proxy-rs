//! 全局与 Key 画像保存时的公共约束

use gateway_admin::model::{problem::SettingsError, settings::validate_request_profiles};
use gateway_core::account::OpaqueProviderData;

#[test]
fn profile_bounds_count_deletions_and_measure_the_encoded_object() {
    let profile = |len| {
        OpaqueProviderData::new(serde_json::Map::from_iter([(
            "v".to_owned(),
            serde_json::Value::String("x".repeat(len)),
        )]))
    };
    // {"v":""} 占用 8 字节
    let full = profile(64 * 1024 - 8);
    let oversized = profile(64 * 1024 - 7);
    let mut updates = vec![None; 255];
    updates.push(Some(&full));
    assert!(validate_request_profiles(updates.iter().copied()).is_ok());
    updates.push(None);
    assert!(matches!(
        validate_request_profiles(updates.into_iter()),
        Err(SettingsError::ProfileCountExceeded { limit: 256 })
    ));
    assert!(matches!(
        validate_request_profiles([Some(&oversized)].into_iter()),
        Err(SettingsError::ProfileSizeExceeded { limit: 64 })
    ));
}
