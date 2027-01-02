//! 验证顶层配置加载、路径解析、显式覆盖与敏感字段脱敏

use std::{fs, process::Command};

use codex_proxy_rs::bootstrap::GatewayConfig;
use gateway_host::LoadableConfig;

const CONFIG_EXAMPLE: &str = include_str!("../../../../../deploy/config.example.yaml");
const POSTGRES_PASSWORD: &str = "111111111111111111111111111111111111111111111111";
const REDIS_PASSWORD: &str = "222222222222222222222222222222222222222222222222";
const ADMIN_PASSWORD: &str = "test-admin-password";
const TOPOLOGY_CHILD_ENV: &str = "CPR_TEST_TOPOLOGY_CHILD";

#[test]
fn config_loader_should_load_complete_terminal_example() {
    parse_config(&valid_config()).expect("terminal config example");
}

#[cfg(unix)]
fn render_installer_config(directory: &std::path::Path, password: &str, short_write: bool) -> bool {
    let deploy = directory.join("deploy");
    fs::create_dir_all(&deploy).unwrap();
    fs::write(deploy.join("config.example.yaml"), CONFIG_EXAMPLE).unwrap();
    Command::new("bash")
        .env_clear()
        .env("INSTALL_DIR", directory)
        .env("ADMIN_PASSWORD", password)
        .args([
            "-c",
            r#"source "$1"
               validate_admin_password "$ADMIN_PASSWORD"
               if [[ "$2" == "true" ]]; then
                   trap '' XFSZ
                   ulimit -f 1
               fi
               patch_config "$3" "$4" "$ADMIN_PASSWORD""#,
            "installer",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../../deploy/install.sh"),
            &short_write.to_string(),
            POSTGRES_PASSWORD,
            REDIS_PASSWORD,
        ])
        .output()
        .expect("run installer configuration functions")
        .status
        .success()
}

#[cfg(unix)]
#[test]
fn installer_should_reject_padded_weak_passwords_before_writing_configuration() {
    let directory = tempfile::tempdir().unwrap();
    for password in [
        "            ",
        "  too-short  ",
        "  Codex-Proxy-RS  ",
        "\u{a0}Codex-Proxy-RS\u{a0}",
        "\u{3000}Codex-Proxy-RS\u{2007}",
    ] {
        assert_rejected(valid_config().replace(ADMIN_PASSWORD, password));
        assert!(!render_installer_config(directory.path(), password, false));
        assert!(!directory.path().join("deploy/config.yaml").exists());
    }
    assert!(!render_installer_config(
        directory.path(),
        "测试用短口令",
        false
    ));
}

#[cfg(unix)]
#[test]
fn installer_should_limit_the_untrimmed_password_by_utf8_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let password = "测".repeat(1365) + "a";
    assert!(!render_installer_config(
        directory.path(),
        &format!("{password} "),
        false,
    ));
    assert!(!directory.path().join("deploy/config.yaml").exists());
    assert!(render_installer_config(directory.path(), &password, false));
}

#[cfg(unix)]
#[test]
fn installer_should_publish_only_complete_configuration_and_allow_retry_after_write_failure() {
    let directory = tempfile::tempdir().unwrap();
    let deploy = directory.path().join("deploy");
    let password = "  有效的初始密码'valid  ";
    assert!(!render_installer_config(directory.path(), password, true));
    assert!(!deploy.join("config.yaml").exists());
    assert_eq!(fs::read_dir(&deploy).unwrap().count(), 1);
    assert!(render_installer_config(directory.path(), password, false));
    let config = fs::read_to_string(deploy.join("config.yaml")).unwrap();
    parse_config(&config).expect("load installer configuration after retry");
    assert!(config_document(&config)["admin"]["default_password"] == password);
    assert!(!render_installer_config(
        directory.path(),
        ADMIN_PASSWORD,
        false
    ));
    assert_eq!(
        fs::read_to_string(deploy.join("config.yaml")).unwrap(),
        config
    );
    assert_eq!(fs::read_dir(deploy).unwrap().count(), 2);
}

#[test]
fn config_loader_should_resolve_paths_relative_to_config_file() {
    let (config, _directory) = parse_config(&valid_config()).expect("resolved config");
    let debug = format!("{config:?}");
    assert!(debug.contains(".runtime/data"));
    assert!(debug.contains(".runtime/logs"));
    assert!(debug.contains("frontend/dist"));
}

#[test]
fn config_loader_should_share_resolved_assets_with_system_update() {
    const CHILD_ENV: &str = "CPR_TEST_UPDATE_ASSETS_CHILD";
    let Ok(case) = std::env::var(CHILD_ENV) else {
        // 使用子进程覆盖无环境变量、Docker 路径和相对路径，避免污染并行测试
        for (case, web_dist) in [
            ("binary", None),
            ("docker", Some("/app/web/dist")),
            ("relative", Some("../custom/dist")),
        ] {
            let mut child = Command::new(std::env::current_exe().expect("test executable"));
            child
                .args([
                    "--exact",
                    "bootstrap::config::config_loader_should_share_resolved_assets_with_system_update",
                ])
                .env(CHILD_ENV, case)
                .env_remove("CPR_WEB_DIST_DIR");
            if let Some(web_dist) = web_dist {
                child.env("CPR_WEB_DIST_DIR", web_dist);
            }
            let output = child.output().expect("isolated configuration test");
            assert!(
                output.status.success(),
                "{case}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    };
    let mut document = valid_config_document();
    document["api"]["asset_directory"] = serde_json::json!("../web/dist");
    let (config, directory) = parse_config(&document.to_string()).expect("binary configuration");
    let assets = match case.as_str() {
        "docker" => std::path::PathBuf::from("/app/web/dist"),
        "relative" => directory.path().join("deploy/../custom/dist"),
        _ => directory.path().join("deploy/../web/dist"),
    };
    let debug = format!("{config:?}");
    assert!(debug.contains(&format!("asset_directory: {assets:?}")));
    assert!(debug.contains(&format!("web_dist_dir: Some({assets:?})")));
}

#[test]
fn config_loader_requires_runtime_data_dir_and_request_id_header() {
    for (section, field) in [("host", "runtime_data_dir"), ("api", "request_id_header")] {
        let mut config = valid_config_document();
        config[section]
            .as_object_mut()
            .unwrap()
            .remove(field)
            .expect("required example field");
        assert!(
            parse_config(&config.to_string()).is_err(),
            "missing {section}.{field}"
        );
    }
}

#[test]
fn config_loader_should_apply_only_explicit_topology_overrides() {
    let invalid = valid_config()
        .replace("host: '127.0.0.1'", "host: ''")
        .replace("port: 8080", "port: 0")
        .replace(
            "url: 'postgres://codex_proxy@127.0.0.1:5432/codex_proxy'",
            "url: 'invalid-postgres-url'",
        )
        .replace("url: 'redis://127.0.0.1:6379/'", "url: 'invalid-redis-url'")
        .replace(POSTGRES_PASSWORD, "invalid-postgres-password")
        .replace(REDIS_PASSWORD, "invalid-redis-password");
    if std::env::var_os(TOPOLOGY_CHILD_ENV).is_some() {
        parse_config(&invalid).expect("explicit package-owned environment overrides");
        return;
    }
    assert!(parse_config(&invalid).is_err());
    let status = Command::new(std::env::current_exe().expect("current test executable"))
        .args([
            "--exact",
            "bootstrap::config::config_loader_should_apply_only_explicit_topology_overrides",
        ])
        .env(TOPOLOGY_CHILD_ENV, "1")
        .env("CPR_SERVER_HOST", "127.0.0.1")
        .env("CPR_SERVER_PORT", "8080")
        .env(
            "CPR_DATABASE_URL",
            "postgres://codex_proxy@127.0.0.1:5432/codex_proxy",
        )
        .env("CPR_REDIS_URL", "redis://127.0.0.1:6379/")
        .env(
            "CPR_DATABASE_PASSWORD",
            "RdsTest9!abcdefGhRdsTest9!abcdefGh",
        )
        .env("CPR_REDIS_PASSWORD", "ManagedRedis9!abcdefGh")
        .status()
        .expect("run isolated environment override test");
    assert!(status.success());
}

#[test]
fn bootstrap_config_debug_should_redact_all_passwords() {
    let (config, _directory) = parse_config(&valid_config()).expect("config");
    let debug = format!("{config:?}");
    assert!(!debug.contains(POSTGRES_PASSWORD));
    assert!(!debug.contains(REDIS_PASSWORD));
    assert!(!debug.contains(ADMIN_PASSWORD));
    assert!(debug.contains("[REDACTED]"));
}

#[test]
fn config_loader_should_ignore_unknown_fields_in_configuration_sections() {
    let mut document = valid_config_document();
    document["host"]["system_update"] = serde_json::json!({});
    document["store"]["pool"] = serde_json::json!({});
    document["openai"] = serde_json::json!({});
    for path in [
        "",
        "/host",
        "/host/listen",
        "/host/logging",
        "/host/logging/file",
        "/host/system_update",
        "/store",
        "/store/database",
        "/store/redis",
        "/store/pool",
        "/admin",
        "/client",
        "/api",
        "/openai",
    ] {
        let mut extended = document.clone();
        extended.pointer_mut(path).expect("configuration section")["unused_setting"] =
            serde_json::json!({"nested": [true, null, "ignored"]});
        parse_config(&extended.to_string())
            .unwrap_or_else(|error| panic!("unknown field in {path}: {error}"));
    }
}

#[test]
fn config_loader_should_reject_invalid_known_fields_alongside_unknown_fields() {
    for port in [serde_json::json!(0), serde_json::json!("not-a-port")] {
        let mut document = valid_config_document();
        document["host"]["listen"]["unused_setting"] = serde_json::json!(true);
        document["host"]["listen"]["port"] = port;
        assert_rejected(document.to_string());
    }
}

#[test]
fn config_loader_should_report_startup_configuration_diagnostics() {
    const CHILD_ENV: &str = "CPR_TEST_CONFIG_DIAGNOSTICS_CHILD";
    const UNUSED_SECRET: &str = "unused-value-must-not-appear-in-diagnostics";
    if std::env::var_os(CHILD_ENV).is_some() {
        gateway_host::load_config::<GatewayConfig>().expect("startup configuration");
        return;
    }
    for case in [
        "normal",
        "unused",
        "missing",
        "timezoneEmpty",
        "timezoneInvalid",
        "timezoneNull",
        "timezoneType",
    ] {
        let mut document = valid_config_document();
        if case == "unused" {
            document["openai"]["unused_setting"] = serde_json::json!(UNUSED_SECRET);
        } else if case == "missing" {
            document["host"]["listen"]
                .as_object_mut()
                .unwrap()
                .remove("port");
        }
        if case.starts_with("timezone") {
            document["host"]["timezone"] = match case {
                "timezoneEmpty" => serde_json::json!(""),
                "timezoneInvalid" => serde_json::json!(UNUSED_SECRET),
                "timezoneNull" => serde_json::json!(null),
                _ => serde_json::json!(8),
            };
        }
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("deploy")).unwrap();
        fs::write(
            directory.path().join("deploy/config.yaml"),
            document.to_string(),
        )
        .unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bootstrap::config::config_loader_should_report_startup_configuration_diagnostics",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .current_dir(directory.path())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.success(),
            case != "missing" && !case.starts_with("timezone"),
            "{case}: {stderr}"
        );
        match case {
            "unused" => assert!(
                stderr.contains("openai.unused_setting") && stderr.contains("已忽略"),
                "{stderr}"
            ),
            "missing" => assert!(stderr.contains("host.listen.port"), "{stderr}"),
            case if case.starts_with("timezone") => {
                assert!(stderr.contains("host.timezone"), "{stderr}")
            }
            _ => assert!(!stderr.contains("警告"), "{stderr}"),
        }
        assert!(!stderr.contains(UNUSED_SECRET), "{stderr}");
        assert!(!stderr.contains("services"), "{stderr}");
    }
}

#[test]
fn config_loader_should_allow_missing_provider_configuration() {
    let mut document = valid_config_document();
    document.as_object_mut().unwrap().remove("openai");
    document.as_object_mut().unwrap().remove("xai");
    parse_config(&document.to_string()).expect("providers use defaults when omitted");
}

#[test]
fn config_loader_should_reject_unsupported_schema_version() {
    let mut config = valid_config_document();
    config["schema_version"] = serde_json::json!(2);
    assert_rejected(config.to_string());
}

#[test]
fn config_loader_rejects_passwords_embedded_in_store_urls() {
    for (store, url) in [
        (
            "database",
            "postgres://codex_proxy:embedded@127.0.0.1:5432/codex_proxy",
        ),
        ("redis", "redis://default:embedded@127.0.0.1:6379/"),
    ] {
        let mut config = valid_config_document();
        config["store"][store]["url"] = serde_json::json!(url);
        assert!(
            parse_config(&config.to_string()).is_err(),
            "embedded {store} password"
        );
    }
}

#[test]
fn config_loader_should_accept_managed_store_passwords() {
    for password in [
        "RdsTest9!abcdefGh".to_owned(),
        "RdsTest9!abcdefGhRdsTest9!abcdefGh".to_owned(),
        POSTGRES_PASSWORD.to_owned(),
        "x".repeat(128),
        "Managed@:/?#%&+Password9!".to_owned(),
        "数据库密码".repeat(4),
    ] {
        for field in ["database", "redis"] {
            let mut document = valid_config_document();
            document["store"][field]["password"] = serde_json::json!(password);
            let (config, _directory) =
                parse_config(&document.to_string()).expect("managed store password");
            assert!(!format!("{config:?}").contains(&password));
        }
    }
}

#[test]
fn config_loader_should_reject_invalid_store_passwords() {
    for password in [
        String::new(),
        "x".repeat(15),
        "x".repeat(129),
        " ".repeat(32),
        "\u{3000}".repeat(6),
        "数据库密码".repeat(9),
        "RdsTest9!abcdefGh\u{0000}".to_owned(),
        "RdsTest9!abcdefGh\n".to_owned(),
        "RdsTest9!abcdefGh\t".to_owned(),
        "RdsTest9!abcdefGh\u{007f}".to_owned(),
    ] {
        for field in ["database", "redis"] {
            let mut document = valid_config_document();
            document["store"][field]["password"] = serde_json::json!(password);
            assert_rejected(document.to_string());
        }
    }
}

#[test]
fn config_loader_rejects_weak_admin_passwords_and_compose_interpolation() {
    for password in ["password", "unsafe$password"] {
        let mut config = valid_config_document();
        config["admin"]["default_password"] = serde_json::json!(password);
        assert_rejected(config.to_string());
    }
}

#[test]
fn config_loader_should_default_missing_client_section() {
    let mut config = valid_config_document();
    config
        .as_object_mut()
        .expect("example config mapping")
        .remove("client")
        .expect("example client section");
    parse_config(&config.to_string()).expect("client defaults when the section is omitted");
}

#[test]
fn config_loader_requires_a_positive_ttl_for_an_explicit_client_section() {
    let mut config = valid_config_document();
    config["client"]["session_ttl_minutes"] = serde_json::json!(0);
    assert_rejected(config.to_string());
    config["client"]
        .as_object_mut()
        .unwrap()
        .remove("session_ttl_minutes")
        .unwrap();
    assert_rejected(config.to_string());
}

#[test]
fn config_loader_should_reject_disabled_all_log_outputs() {
    let mut config = valid_config_document();
    let logging = &mut config["host"]["logging"];
    logging["stdout"] = serde_json::json!(false);
    logging["file"]["enabled"] = serde_json::json!(false);
    assert_rejected(config.to_string());
}

#[test]
fn config_loader_should_reject_zero_server_port() {
    let mut config = valid_config_document();
    config["host"]["listen"]["port"] = serde_json::json!(0);
    assert_rejected(config.to_string());
}

fn assert_rejected(config: String) {
    assert!(parse_config(&config).is_err());
}

fn valid_config() -> String {
    CONFIG_EXAMPLE
        .replacen(
            "password: &postgres_password ''",
            &format!("password: &postgres_password '{POSTGRES_PASSWORD}'"),
            1,
        )
        .replacen(
            "password: &redis_password ''",
            &format!("password: &redis_password '{REDIS_PASSWORD}'"),
            1,
        )
        .replace(
            "default_password: ''",
            &format!("default_password: '{ADMIN_PASSWORD}'"),
        )
}

fn valid_config_document() -> serde_json::Value {
    config_document(&valid_config())
}

fn config_document(source: &str) -> serde_json::Value {
    // 按字段修改样例，避免注释或排版变化让测试输入悄悄失效；JSON 仍可由 YAML 文件入口加载
    config::Config::builder()
        .add_source(config::File::from_str(source, config::FileFormat::Yaml))
        .build()
        .and_then(config::Config::try_deserialize)
        .expect("example config document")
}

fn parse_config(config: &str) -> Result<(GatewayConfig, tempfile::TempDir), String> {
    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    let deploy = directory.path().join("deploy");
    fs::create_dir(&deploy).map_err(|error| error.to_string())?;
    let path = deploy.join("config.yaml");
    fs::write(&path, config).map_err(|error| error.to_string())?;
    let mut config = config::Config::builder()
        .add_source(config::File::from(path).required(true))
        .build()
        .and_then(config::Config::try_deserialize::<GatewayConfig>)
        .map_err(|error| error.to_string())?;
    config
        .resolve_and_validate(&deploy)
        .map_err(|error| error.to_string())?;
    Ok((config, directory))
}

#[test]
fn deployment_timezone_defaults_and_valid_override_are_loaded() {
    let mut document = valid_config_document();
    document["host"].as_object_mut().unwrap().remove("timezone");
    let (_config, _directory) = parse_config(&document.to_string()).unwrap();
    let host: gateway_host::config::HostConfig =
        serde_json::from_value(document["host"].clone()).unwrap();
    assert_eq!(host.timezone.name(), "Asia/Shanghai");
    document["host"]["timezone"] = serde_json::json!("Asia/Kathmandu");
    let (_config, _directory) = parse_config(&document.to_string()).unwrap();
    let host: gateway_host::config::HostConfig =
        serde_json::from_value(document["host"].clone()).unwrap();
    assert_eq!(host.timezone.name(), "Asia/Kathmandu");
}
