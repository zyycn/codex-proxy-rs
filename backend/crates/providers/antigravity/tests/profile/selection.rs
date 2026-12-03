//! 三平台客户端身份、冻结版本与非法配置边界

use crate::profile::{ClientProfile, Selection, object};
use serde_json::json;

#[test]
fn client_presets_resolve_platform_and_frozen_version() {
    for (platform, os, arch) in [
        ("macos", "darwin", "arm64"),
        ("linux", "linux", "amd64"),
        ("windows", "windows", "amd64"),
    ] {
        for (client, subclient, version, cl, auth) in [
            ("desktop", "hub", "2.37.0", "1033035865", ""),
            (
                "cli",
                "cli",
                "1.5.23",
                "1035033525",
                "; auth_method=consumer",
            ),
        ] {
            let selection = Selection::parse(&object(json!({"client":client,"platform":platform,"versionMode":"latest","clientVersion":null,"arch":null}))).unwrap();
            let initial = selection
                .resolve(selection.client.baseline(), Some(cl.parse().unwrap()))
                .frozen();
            let frozen = selection.resolve("9.8.7", None).frozen();
            let profile = ClientProfile::from_frozen(&frozen).unwrap();
            // 发布版本变化后不混入另一个版本的 CL
            assert_eq!(
                profile.user_agent(),
                format!(
                    "antigravity/{subclient}/9.8.7 (aidev_client; os_type={os}; arch={arch}{auth})"
                )
            );
            let original = ClientProfile::from_frozen(&initial).unwrap();
            assert_eq!(
                original.user_agent(),
                format!(
                    "antigravity/{subclient}/{version} (aidev_client; os_type={os}; arch={arch}; cl={cl}{auth})"
                )
            );
            assert_ne!(original.user_agent(), profile.user_agent());
        }
    }
}

#[test]
fn fixed_version_rejects_header_injection_and_incomplete_selection() {
    for value in [
        json!({"client":"desktop","platform":"macos","versionMode":"fixed","clientVersion":"1.0.0\r\nother","arch":null}),
        json!({"client":"desktop","platform":"macos","versionMode":"fixed","clientVersion":null,"arch":null}),
        json!({"client":"desktop","platform":"macos","versionMode":"latest","clientVersion":"1.0.0","arch":null}),
    ] {
        assert!(Selection::parse(&object(value)).is_err());
    }
    let selected = Selection::parse(&object(json!({"client":"cli","platform":"linux","versionMode":"fixed","clientVersion":"1.5.23","arch":"arm64"}))).unwrap();
    assert_eq!(
        selected.resolve("9.9.9", Some(987654321)).user_agent(),
        "antigravity/cli/1.5.23 (aidev_client; os_type=linux; arch=arm64; auth_method=consumer)"
    );
}

#[test]
fn arbitrary_verified_build_is_frozen_without_a_static_version_map() {
    let selection = Selection::default();
    let frozen = selection.resolve("41.8.12", Some(9_876_543_210)).frozen();
    let newer = selection.resolve("41.8.13", Some(9_876_543_211));
    let profile = ClientProfile::from_frozen(&frozen).unwrap();
    assert!(profile.user_agent().contains("/41.8.12 "));
    assert!(profile.user_agent().contains("cl=9876543210"));
    assert!(newer.user_agent().contains("cl=9876543211"));
    for version in [selection.client.baseline(), "41.8.12"] {
        assert!(
            !selection
                .resolve(version, None)
                .user_agent()
                .contains("cl=")
        );
    }
}

#[test]
fn system_prompt_defaults_and_customization_are_frozen_with_the_profile() {
    let mut selection = Selection::default();
    let default = selection.resolve("2.37.0", None);
    assert!(default.system_prompt.starts_with("You are Antigravity,"));
    selection.system_prompt = Some("Use the fixture instruction.".into());
    let frozen = selection.resolve("2.37.0", None).frozen();
    selection.system_prompt = Some("New configuration.".into());
    assert_eq!(
        ClientProfile::from_frozen(&frozen).unwrap().system_prompt,
        "Use the fixture instruction."
    );
    selection.system_prompt = Some(" \n".into());
    let reset = Selection::parse(&selection.configuration()).unwrap();
    assert_eq!(
        reset.resolve("2.37.0", None).system_prompt,
        default.system_prompt
    );
    for prompt in ["x".repeat(16 * 1024 + 1), "\0".into()] {
        selection.system_prompt = Some(prompt);
        assert!(Selection::parse(&selection.configuration()).is_err());
    }
}
