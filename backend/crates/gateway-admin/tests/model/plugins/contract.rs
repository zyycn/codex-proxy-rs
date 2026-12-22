//! 跨模块行为合同测试

use super::*;

#[test]
fn metadata_ignores_unknown_fields_at_each_object_boundary() {
    let mut original = metadata();
    original["icon"] = json!({"light": "light.svg", "dark": "dark.svg"});
    original["stateNamespaces"] = json!([{
        "namespace": "cache", "schemaVersion": 1, "schemaSha256": "b".repeat(64),
        "schema": {}, "maximumRecords": 10, "maximumBytes": 1024,
        "maximumValueBytes": 128, "migratesFrom": []
    }]);
    let expected: PluginArtifactMetadata = serde_json::from_value(original.clone()).unwrap();
    for path in ["", "/contributes/middleware", "/icon", "/stateNamespaces/0"] {
        let mut extended = original.clone();
        extended.pointer_mut(path).unwrap()["futureField"] = json!({"enabled": true});
        assert_eq!(
            serde_json::from_value::<PluginArtifactMetadata>(extended).unwrap(),
            expected,
            "unknown field at {path}"
        );
    }
}

#[test]
fn metadata_defaults_only_optional_fields() {
    let mut minimal = metadata();
    let expected: PluginArtifactMetadata = serde_json::from_value(minimal.clone()).unwrap();
    for field in ["configurationSchema", "secretFields", "stateNamespaces"] {
        minimal.as_object_mut().unwrap().remove(field);
    }
    for field in ["stages", "inputFormats", "outputFormats"] {
        minimal["contributes"]["middleware"]
            .as_object_mut()
            .unwrap()
            .remove(field);
    }
    assert_eq!(
        serde_json::from_value::<PluginArtifactMetadata>(minimal).unwrap(),
        expected
    );
}

#[test]
fn metadata_requires_identity_and_execution_facts() {
    for path in [
        "/pluginId",
        "/version",
        "/name",
        "/publisher",
        "/sha256",
        "/platforms",
        "/contributes",
        "/contributes/middleware/id",
        "/contributes/middleware/version",
    ] {
        let mut incomplete = metadata();
        let (parent, field) = path.rsplit_once('/').unwrap();
        let object = incomplete
            .pointer_mut(parent)
            .unwrap()
            .as_object_mut()
            .unwrap();
        assert!(object.remove(field).is_some(), "{path}");
        assert!(
            serde_json::from_value::<PluginArtifactMetadata>(incomplete).is_err(),
            "missing {path}"
        );
    }
}

#[test]
fn metadata_rejects_wrong_types_in_known_fields() {
    for (path, value) in [
        ("/version", json!(1)),
        ("/secretFields", json!(false)),
        ("/stateNamespaces", json!({})),
        ("/contributes/middleware/version", json!("3")),
        ("/contributes/middleware/stages", json!("http")),
    ] {
        let mut invalid = metadata();
        *invalid.pointer_mut(path).unwrap() = value;
        assert!(
            serde_json::from_value::<PluginArtifactMetadata>(invalid).is_err(),
            "wrong type at {path}"
        );
    }
}
