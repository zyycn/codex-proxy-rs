//! 跨模块行为合同测试

use super::*;

#[test]
fn client_key_authorization_requires_an_enabled_key() {
    for enabled in [false, true] {
        let policy = ClientPolicy::new(
            ClientApiKeyId::new("key_client").expect("valid key ID"),
            plaintext("sk_client_secret"),
            account_scope(),
            enabled,
            RateLimits::unlimited(),
        );

        assert_eq!(policy.authorize().is_ok(), enabled);
    }
}

#[test]
fn zero_rate_limits_should_mean_unlimited() {
    assert_eq!(RateLimits::unlimited().requests_per_minute, 0);
}

#[test]
fn plaintext_client_key_debug_should_be_redacted() {
    let key = plaintext("sk_must_not_appear");

    let debug = format!("{key:?}");
    assert!(!debug.contains("must_not_appear"));
    assert_eq!(key.expose_for_auth(), "sk_must_not_appear");
}

#[test]
fn client_keys_preserve_nonempty_visible_ascii_without_prefix_or_length_limits() {
    for value in [
        "q".to_owned(),
        "!@#$%^&*()[]{}:;,.?/+=~|\\".to_owned(),
        "x".repeat(8192),
    ] {
        assert_eq!(plaintext(&value).expose_for_auth(), value);
    }
    for value in [
        "",
        " ",
        " key",
        "key ",
        "key\n",
        "key\tvalue",
        "key\u{7f}",
        "密钥",
    ] {
        assert!(PlaintextClientApiKey::new(value).is_err());
    }
}

#[test]
fn client_key_validity_includes_the_start_and_excludes_the_end() {
    use gateway_core::policy::{ClientKeyValidity, ClientKeyValidityStatus};
    let start = chrono::Utc::now();
    let end = start + chrono::TimeDelta::days(7);
    let range = ClientKeyValidity {
        starts_at: Some(start),
        expires_at: Some(end),
    };
    assert!(range.is_valid());
    assert_eq!(
        range.status_at(start - chrono::TimeDelta::milliseconds(1)),
        ClientKeyValidityStatus::Scheduled
    );
    assert_eq!(range.status_at(start), ClientKeyValidityStatus::Active);
    assert_eq!(range.status_at(end), ClientKeyValidityStatus::Expired);
    assert!(
        !ClientKeyValidity {
            expires_at: Some(start),
            ..range
        }
        .is_valid()
    );
    assert!(
        !ClientKeyValidity {
            starts_at: None,
            ..range
        }
        .is_valid()
    );
    assert!(ClientKeyValidity::default().is_valid());
}
