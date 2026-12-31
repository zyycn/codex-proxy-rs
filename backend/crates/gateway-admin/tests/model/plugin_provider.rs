//! 第三方平台命名空间与资源键约束

use gateway_admin::model::{
    plugin_provider::{valid_authentication_kind, valid_provider_id},
    plugin_resources::valid_resource_key,
};

#[test]
fn provider_prefix_cannot_claim_native_names_or_include_model_paths() {
    assert!(valid_provider_id("p-team-a"));
    assert!(valid_provider_id(&format!("p-{}", "a".repeat(62))));
    for name in [
        "openai",
        "p-",
        "p-/",
        "p-chat/other",
        "p--other",
        "p-A",
        "p-team-",
        "p-a_b",
    ] {
        assert!(!valid_provider_id(name), "{name}");
    }
    assert!(!valid_provider_id(&format!("p-{}", "a".repeat(63))));
}

#[test]
fn custom_authentication_names_preserve_case_and_use_the_storage_byte_limit() {
    for name in ["Vendor.Device:v2", "Challenge signature", "设备凭据"] {
        assert!(valid_authentication_kind(name));
    }
    assert!(valid_authentication_kind(&"a".repeat(128)));
    assert!(!valid_authentication_kind(&"账".repeat(43)));
    for name in ["", "  ", "sign\u{0}", "a\nb"] {
        assert!(!valid_authentication_kind(name));
    }
}

#[test]
fn stable_resource_keys_have_the_same_grammar_for_accounts_groups_and_keys() {
    assert!(valid_resource_key("one.team_2-dev"));
    for key in ["", " foo", "_team", "USER", "a/b", "a\0b"] {
        assert!(!valid_resource_key(key), "{key:?}");
    }
}
