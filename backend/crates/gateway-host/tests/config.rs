//! 验证宿主配置默认值、资源路径与系统更新参数解析

use std::path::PathBuf;

use gateway_host::config::{
    FileLoggingConfig, GatewayRelayConfig, HostConfig, ListenConfig, LoggingConfig,
};
use gateway_host::system_update::SystemUpdateConfig;

use crate::support::host::{CHILD_PROCESS_ENV, child_command};

#[tokio::test]
async fn gateway_relay_only_advertises_concrete_endpoints() {
    const TEST: &str = "config::gateway_relay_only_advertises_concrete_endpoints";
    const BIND: &str = "CPR_CLUSTER_BIND";
    const ADVERTISE: &str = "CPR_CLUSTER_ADVERTISE";
    const MODE: &str = "CPR_GATEWAY_RELAY_MODE";
    const TLS_DIR: &str = "CPR_GATEWAY_TLS_DIR";
    if std::env::var(CHILD_PROCESS_ENV).as_deref() == Ok(TEST) {
        let expected = std::env::var("EXPECTED_RELAY").unwrap();
        match GatewayRelayConfig::from_env("east-1".to_owned()).await {
            Ok(config) => {
                assert_eq!(config.bind.to_string(), std::env::var(BIND).unwrap());
                assert_eq!(config.advertise.to_string(), expected);
            }
            Err(gateway_host::ConfigError::InvalidEnvironment(name)) => assert_eq!(name, expected),
            Err(error) => panic!("{error}"),
        }
        return;
    }
    // 每组在独立进程中读取真实环境，避免并行用例互相覆盖配置
    for (bind, advertise, mode, tls_dir, expected) in [
        ("127.0.0.1:9101", None, None, Some("tls"), "127.0.0.1:9101"),
        (
            "[2001:db8::1]:9101",
            None,
            Some("native"),
            Some("tls"),
            "[2001:db8::1]:9101",
        ),
        ("127.0.0.1:9101", None, Some("mesh"), None, "127.0.0.1:9101"),
        (
            "127.0.0.1:9101",
            None,
            Some("mesh"),
            Some("ignored-in-mesh-mode"),
            "127.0.0.1:9101",
        ),
        ("127.0.0.1:9101", None, Some("automatic"), Some("tls"), MODE),
        ("127.0.0.1:9101", None, None, None, TLS_DIR),
        (
            "0.0.0.0:9101",
            Some("192.0.2.1:19101"),
            None,
            Some("tls"),
            "192.0.2.1:19101",
        ),
        (
            "[::]:9101",
            Some("[2001:db8::1]:9102"),
            None,
            Some("tls"),
            "[2001:db8::1]:9102",
        ),
        ("0.0.0.0:9101", None, None, Some("tls"), ADVERTISE),
        ("127.0.0.1:9101", Some(""), None, Some("tls"), ADVERTISE),
        (
            "127.0.0.1:9101",
            Some("[::]:9102"),
            None,
            Some("tls"),
            ADVERTISE,
        ),
        (
            "127.0.0.1:9101",
            Some("224.0.0.1:9102"),
            None,
            Some("tls"),
            ADVERTISE,
        ),
        (
            "127.0.0.1:9101",
            Some("192.0.2.1:0"),
            None,
            Some("tls"),
            ADVERTISE,
        ),
        ("127.0.0.1:0", None, None, Some("tls"), BIND),
        ("192.0.2.1", None, None, Some("tls"), BIND),
    ] {
        let mut child = child_command(TEST);
        child
            .env(BIND, bind)
            .env_remove(ADVERTISE)
            .env_remove(MODE)
            .env_remove(TLS_DIR)
            .env("EXPECTED_RELAY", expected);
        if let Some(value) = mode {
            child.env(MODE, value);
        }
        if let Some(value) = tls_dir {
            child.env(TLS_DIR, value);
        }
        if let Some(value) = advertise {
            child.env(ADVERTISE, value);
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{bind} {advertise:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn host_config_validates_the_running_version_before_initialization() {
    let mut config = valid_config();
    config.system_update.version = "v1.2.3-beta.1".to_owned();
    assert_eq!(
        config.system_update.running_version().unwrap().to_string(),
        "1.2.3-beta.1"
    );
    config.system_update.version = "latest".to_owned();
    assert!(matches!(
        config.resolve_and_validate(
            std::path::Path::new("/srv/gateway/deploy"),
            std::path::Path::new("/srv/gateway/web/dist"),
        ),
        Err(gateway_host::ConfigError::InvalidField(
            "host.system_update.version"
        ))
    ));
}

#[test]
fn host_config_should_default_update_assets_to_the_resolved_api_directory() {
    let mut config = valid_config();
    config.system_update.web_dist_dir = None;
    let assets = std::path::Path::new("/srv/gateway/web/dist");

    config
        .resolve_and_validate(std::path::Path::new("/srv/gateway/deploy"), assets)
        .expect("host config");

    assert_eq!(config.system_update.web_dist_dir.as_deref(), Some(assets));
}

#[test]
fn host_config_should_preserve_explicit_update_asset_directory() {
    let mut config = valid_config();
    config.system_update.web_dist_dir = Some(PathBuf::from("../custom/dist"));

    config
        .resolve_and_validate(
            std::path::Path::new("/srv/gateway/deploy"),
            std::path::Path::new("/srv/gateway/web/dist"),
        )
        .expect("host config");

    assert_eq!(
        config.system_update.web_dist_dir,
        Some(PathBuf::from("/srv/gateway/deploy/../custom/dist"))
    );
}

#[test]
fn host_config_should_reject_empty_update_asset_directory() {
    let mut config = valid_config();
    config.system_update.web_dist_dir = Some(PathBuf::new());

    assert!(matches!(
        config.resolve_and_validate(
            std::path::Path::new("/srv/gateway/deploy"),
            std::path::Path::new("/srv/gateway/web/dist"),
        ),
        Err(gateway_host::ConfigError::InvalidField(
            "host.system_update.web_dist_dir"
        ))
    ));
}

#[test]
fn host_config_resolves_resource_paths_relative_to_configuration() {
    let mut config = valid_config();
    config
        .resolve_and_validate(
            std::path::Path::new("/srv/gateway"),
            std::path::Path::new("/srv/gateway/web/dist"),
        )
        .expect("valid host config");

    assert_eq!(
        config.logging.file.directory,
        PathBuf::from("/srv/gateway/.runtime/logs")
    );
    assert_eq!(
        config.runtime_data_dir(),
        PathBuf::from("/srv/gateway/runtime-data")
    );
    assert_eq!(
        (
            config.system_update.update_state_file,
            config.system_update.update_lock_file,
            config.system_update.update_temp_dir,
        ),
        (
            PathBuf::from("/srv/gateway/runtime-data/update-state.json"),
            PathBuf::from("/srv/gateway/runtime-data/update.lock"),
            PathBuf::from("/srv/gateway/runtime-data/update-tmp"),
        )
    );
}

#[test]
fn host_config_rejects_zero_worker_shutdown_window() {
    let mut config = valid_config();
    config.worker_shutdown_timeout_seconds = 0;

    assert!(
        config
            .resolve_and_validate(
                std::path::Path::new("/srv/gateway"),
                std::path::Path::new("/srv/gateway/web/dist"),
            )
            .is_err()
    );
}

#[test]
fn file_logging_rejects_zero_retention() {
    let mut config = valid_config();
    config.logging.file.retention_days = 0;
    let error = config
        .resolve_and_validate(
            std::path::Path::new("/srv/gateway"),
            std::path::Path::new("/srv/gateway/web/dist"),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        gateway_host::ConfigError::InvalidField("host.logging.file.retention_days")
    ));
}

#[test]
fn logging_defaults_to_synchronous_compression_and_bounded_queues() {
    let value = serde_json::json!({
        "level": "info", "stdout": true,
        "file": { "enabled": true, "directory": "logs", "max_file_size_mb": 20 }
    });
    let config: LoggingConfig = serde_json::from_value(value).unwrap();
    assert!(config.request_dump_ingress);
    assert_eq!(config.request_dump_retention_days, 1.0);
    assert_eq!(config.file.retention_days, 7);
    assert!(!config.file.async_compression);
    assert!(!config.file.async_rotation);
    assert_eq!(config.file.queue_capacity, 4096);
    assert_eq!(config.file.queue_size_mb, 64);
    assert!(!config.oauth_recovery);
}

#[test]
fn file_logging_validates_queue_limits_from_yaml() {
    let mut config = valid_config();
    let yaml = "
enabled: false
directory: logs
max_file_size_mb: 20
async_compression: true
async_rotation: true
queue_capacity: 8192
queue_size_mb: 128
";
    config.logging.file = config::Config::builder()
        .add_source(config::File::from_str(yaml, config::FileFormat::Yaml))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    config.logging.request_dump = true;
    let base = std::path::Path::new("/srv/gateway");
    config.resolve_and_validate(base, base).unwrap();
    assert!(config.logging.file.async_compression && config.logging.file.async_rotation);
    config.logging.file.async_compression = false;
    assert!(matches!(
        config.resolve_and_validate(base, base),
        Err(gateway_host::ConfigError::InvalidField(
            "host.logging.file.async_rotation"
        ))
    ));
    config.logging.file.async_compression = true;
    assert_eq!(config.logging.file.queue_capacity, 8192);
    assert_eq!(config.logging.file.queue_size_mb, 128);
    for (capacity, size, field) in [
        (0, 1, "host.logging.file.queue_capacity"),
        (1, 0, "host.logging.file.queue_size_mb"),
        (1, usize::MAX, "host.logging.file.queue_size_mb"),
    ] {
        config.logging.file.queue_capacity = capacity;
        config.logging.file.queue_size_mb = size;
        assert!(matches!(
            config.resolve_and_validate(base, base),
            Err(gateway_host::ConfigError::InvalidField(key)) if key == field
        ));
    }
}

#[test]
fn request_dump_retention_accepts_integer_and_fractional_yaml_days() {
    for (input, expected) in [("1", 1.0), ("0.5", 0.5), ("0.25", 0.25), ("1.5", 1.5)] {
        let yaml = format!(
            "level: info\nstdout: true\nrequest_dump_retention_days: {input}\nfile:\n  enabled: true\n  directory: logs\n  max_file_size_mb: 20\n"
        );
        let mut config = valid_config();
        config.logging = config::Config::builder()
            .add_source(config::File::from_str(&yaml, config::FileFormat::Yaml))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap();
        config
            .resolve_and_validate(
                std::path::Path::new("/srv/gateway"),
                std::path::Path::new("/srv/gateway/web/dist"),
            )
            .unwrap();
        assert_eq!(config.logging.request_dump_retention_days, expected);
    }
}

#[test]
fn request_dump_retention_rejects_invalid_durations() {
    for days in [
        0.0,
        -0.5,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::MAX,
        1e-20,
    ] {
        let mut config = valid_config();
        config.logging.request_dump_retention_days = days;
        let error = config
            .resolve_and_validate(
                std::path::Path::new("/srv/gateway"),
                std::path::Path::new("/srv/gateway/web/dist"),
            )
            .unwrap_err();
        assert!(matches!(
            error,
            gateway_host::ConfigError::InvalidField("host.logging.request_dump_retention_days")
        ));
    }
}

#[test]
fn dedicated_file_channels_can_be_enabled_without_application_sinks() {
    for oauth_recovery in [false, true] {
        let mut config = valid_config();
        config.logging.stdout = false;
        config.logging.file.enabled = false;
        config.logging.oauth_recovery = oauth_recovery;
        config.logging.request_dump = !oauth_recovery;
        config
            .resolve_and_validate(
                std::path::Path::new("/srv/gateway"),
                std::path::Path::new("/srv/gateway/web/dist"),
            )
            .unwrap();
    }
}

fn valid_config() -> HostConfig {
    let system_update = SystemUpdateConfig {
        update_state_file: PathBuf::from("update-state.json"),
        update_lock_file: PathBuf::from("update.lock"),
        update_temp_dir: PathBuf::from("update-tmp"),
        ..SystemUpdateConfig::default()
    };
    HostConfig {
        timezone: Default::default(),
        listen: ListenConfig {
            host: "127.0.0.1".to_owned(),
            port: 8080,
        },
        runtime_data_dir: PathBuf::from("runtime-data"),
        logging: LoggingConfig {
            level: "info".to_owned(),
            stdout: true,
            file: FileLoggingConfig {
                enabled: true,
                directory: PathBuf::from(".runtime/logs"),
                retention_days: 7,
                max_file_size_mb: 100,
                queue_capacity: 4096,
                queue_size_mb: 64,
                async_compression: false,
                async_rotation: false,
            },
            oauth_recovery: false,
            request_dump: false,
            request_dump_ingress: true,
            request_dump_retention_days: 1.0,
        },
        system_update,
        worker_shutdown_timeout_seconds: 30,
    }
}
