//! 日志测试入口，以及输出开关、关闭日志与部署时区测试

use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use gateway_host::config::{FileLoggingConfig, HostConfig, ListenConfig, LoggingConfig};
use gateway_host::system_update::SystemUpdateConfig;

mod sink;
mod writer;

const LOG_TIMEZONE_ENV: &str = "CPR_LOGGING_TEST_TIMEZONE";
const LOG_DIRECTORY_ENV: &str = "CPR_LOGGING_TEST_DIRECTORY";
const CHILD_PROCESS_ENV: &str = "CPR_LOGGING_TEST_CHILD";
const REQUEST_DUMP_ENABLED_ENV: &str = "CPR_LOGGING_TEST_REQUEST_DUMP_ENABLED";
const APPLICATION_LOG_FILE_PREFIX: &str = "codex-proxy-rs-application.";
const OAUTH_RECOVERY_LOG_FILE_PREFIX: &str = "codex-proxy-rs-oauth-recovery.";
const REQUEST_DUMP_LOG_FILE_PREFIX: &str = "codex-proxy-rs-request-dump.";
const APPLICATION_LOG_TARGET: &str = "logging_test_application";
const APPLICATION_LOG_MARKER: &str = "application-file-filter-test";
const OAUTH_RECOVERY_LOG_TARGET: &str = "oauth_recovery";
const OAUTH_RECOVERY_LOG_MARKER: &str = "oauth-recovery-file-filter-test";
const OAUTH_RECOVERY_PROVIDER: &str = "openai";
const REQUEST_DUMP_LOG_TARGET: &str = "request_dump";
const REQUEST_DUMP_LOG_MARKER: &str = "request-dump-file-filter-test";
const REQUEST_DUMP_SECRET: &str = "unredacted-authorization-value";

#[test]
fn logging_requires_at_least_one_sink() {
    let mut config = HostConfig {
        timezone: Default::default(),
        listen: ListenConfig {
            host: "127.0.0.1".to_owned(),
            port: 8080,
        },
        runtime_data_dir: PathBuf::from("/tmp/runtime-data"),
        logging: LoggingConfig {
            level: "info".to_owned(),
            stdout: false,
            file: FileLoggingConfig {
                enabled: false,
                directory: PathBuf::from("logs"),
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
        system_update: SystemUpdateConfig::default(),
        worker_shutdown_timeout_seconds: 30,
    };

    assert!(
        config
            .resolve_and_validate(
                std::path::Path::new("/tmp"),
                std::path::Path::new("/tmp/web/dist"),
            )
            .is_err()
    );
}

#[test]
fn sensitive_file_logging_is_separate_and_overrides_global_log_level() {
    if env::var_os(CHILD_PROCESS_ENV).is_some() {
        write_sensitive_logs(
            PathBuf::from(env::var_os(LOG_DIRECTORY_ENV).expect("child log directory")),
            env::var(REQUEST_DUMP_ENABLED_ENV).is_ok_and(|value| value == "true"),
        );
        return;
    }

    let directory = tempfile::tempdir().expect("create log directory");
    let output = Command::new(env::current_exe().expect("current test executable"))
        .args([
            "--exact",
            "logging::sensitive_file_logging_is_separate_and_overrides_global_log_level",
            "--nocapture",
        ])
        .env(CHILD_PROCESS_ENV, "1")
        .env(LOG_DIRECTORY_ENV, directory.path())
        .env(REQUEST_DUMP_ENABLED_ENV, "true")
        .env(
            "RUST_LOG",
            "off,logging_test_application=info,oauth_recovery=off,request_dump=trace",
        )
        .output()
        .expect("run logging child process");

    assert!(
        output.status.success(),
        "logging child process failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let application_log = read_log_file_set(directory.path(), APPLICATION_LOG_FILE_PREFIX);
    assert!(application_log.contains(&json_target_field(APPLICATION_LOG_TARGET)));
    assert!(application_log.contains(APPLICATION_LOG_MARKER));
    assert!(!application_log.contains(&json_target_field(OAUTH_RECOVERY_LOG_TARGET)));
    assert!(!application_log.contains(OAUTH_RECOVERY_LOG_MARKER));
    assert!(!application_log.contains(&json_target_field(REQUEST_DUMP_LOG_TARGET)));
    assert!(!application_log.contains(REQUEST_DUMP_SECRET));

    let recovery_log = read_log_file_set(directory.path(), OAUTH_RECOVERY_LOG_FILE_PREFIX);
    assert!(recovery_log.contains(&json_target_field(OAUTH_RECOVERY_LOG_TARGET)));
    assert!(recovery_log.contains(OAUTH_RECOVERY_LOG_MARKER));
    assert!(!recovery_log.contains(&json_target_field(APPLICATION_LOG_TARGET)));
    assert!(!recovery_log.contains(APPLICATION_LOG_MARKER));
    assert!(recovery_log.contains(&format!(r#""provider":"{OAUTH_RECOVERY_PROVIDER}""#)));
    assert!(!recovery_log.contains(&json_target_field(REQUEST_DUMP_LOG_TARGET)));
    assert!(!recovery_log.contains(REQUEST_DUMP_SECRET));

    let request_dump_log = read_log_file_set(directory.path(), REQUEST_DUMP_LOG_FILE_PREFIX);
    assert!(request_dump_log.contains(&json_target_field(REQUEST_DUMP_LOG_TARGET)));
    assert!(request_dump_log.contains(REQUEST_DUMP_LOG_MARKER));
    assert!(request_dump_log.contains(REQUEST_DUMP_SECRET));
    assert!(!request_dump_log.contains(&json_target_field(APPLICATION_LOG_TARGET)));
    assert!(!request_dump_log.contains(APPLICATION_LOG_MARKER));
    assert!(!request_dump_log.contains(&json_target_field(OAUTH_RECOVERY_LOG_TARGET)));
    assert!(!request_dump_log.contains(OAUTH_RECOVERY_LOG_MARKER));

    let disabled_directory = tempfile::tempdir().expect("create disabled log directory");
    let output = Command::new(env::current_exe().expect("current test executable"))
        .args([
            "--exact",
            "logging::sensitive_file_logging_is_separate_and_overrides_global_log_level",
            "--nocapture",
        ])
        .env(CHILD_PROCESS_ENV, "1")
        .env(LOG_DIRECTORY_ENV, disabled_directory.path())
        .env(REQUEST_DUMP_ENABLED_ENV, "false")
        .env(
            "RUST_LOG",
            "off,logging_test_application=info,oauth_recovery=off,request_dump=trace",
        )
        .output()
        .expect("run logging child process with request dump disabled");
    assert!(
        output.status.success(),
        "logging child process failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(!log_file_set_exists(
        disabled_directory.path(),
        REQUEST_DUMP_LOG_FILE_PREFIX
    ));
    let application_log = read_log_file_set(disabled_directory.path(), APPLICATION_LOG_FILE_PREFIX);
    assert!(!application_log.contains(REQUEST_DUMP_SECRET));
}

#[test]
fn ingress_capture_can_be_disabled_without_filtering_model_dumps() {
    const INGRESS_ENV: &str = "CPR_TEST_INGRESS";
    if let Ok(value) = env::var(INGRESS_ENV) {
        let dump_enabled = env::var(REQUEST_DUMP_ENABLED_ENV).unwrap() == "true";
        let mut config = logging_config(
            PathBuf::from(env::var_os(LOG_DIRECTORY_ENV).unwrap()),
            dump_enabled,
        );
        config.logging.request_dump_ingress = value == "true";
        with_logging(config, || {
            let _request = tracing::info_span!("request").entered();
            let capture = tracing::enabled!(target: "request_dump::ingress", tracing::Level::INFO);
            assert_eq!(capture, dump_enabled && value == "true");
            if capture {
                tracing::info!(target: REQUEST_DUMP_LOG_TARGET, stage="ingress.request.body");
            }
            tracing::info!(target: REQUEST_DUMP_LOG_TARGET, stage="client.request.body");
            tracing::info!(target: REQUEST_DUMP_LOG_TARGET, stage="upstream.request.body");
        });
        return;
    }
    for (dump_enabled, enabled) in [(false, true), (true, false), (true, true)] {
        let directory = tempfile::tempdir().unwrap();
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "logging::ingress_capture_can_be_disabled_without_filtering_model_dumps",
                "--nocapture",
            ])
            .env(INGRESS_ENV, enabled.to_string())
            .env(REQUEST_DUMP_ENABLED_ENV, dump_enabled.to_string())
            .env(LOG_DIRECTORY_ENV, directory.path())
            .env(
                "RUST_LOG",
                "info,request_dump::ingress=trace,[request]=debug",
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let application = read_log_file_set(directory.path(), APPLICATION_LOG_FILE_PREFIX);
        assert!(!application.contains(&json_target_field(REQUEST_DUMP_LOG_TARGET)));
        if dump_enabled {
            let body = read_log_file_set(directory.path(), REQUEST_DUMP_LOG_FILE_PREFIX);
            assert_eq!(body.contains("ingress.request.body"), enabled);
            assert!(body.contains("client.request.body") && body.contains("upstream.request.body"));
        } else {
            assert!(!log_file_set_exists(
                directory.path(),
                REQUEST_DUMP_LOG_FILE_PREFIX
            ));
        }
    }
}

#[test]
fn shutdown_logs_remain_visible_on_stdout_with_file_logging_enabled() {
    const MARKER: &str = "shutdown-reason-test";
    if env::var_os(CHILD_PROCESS_ENV).is_some() {
        let mut config = logging_config(
            PathBuf::from(env::var_os(LOG_DIRECTORY_ENV).unwrap()),
            false,
        );
        config.logging.stdout = true;
        with_logging(config, || {
            tracing::info!(target: "gateway_shutdown", reason = "sigterm", marker = MARKER);
            tracing::info!(target: APPLICATION_LOG_TARGET, marker = APPLICATION_LOG_MARKER);
        });
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "logging::shutdown_logs_remain_visible_on_stdout_with_file_logging_enabled",
            "--nocapture",
        ])
        .env(CHILD_PROCESS_ENV, "1")
        .env(LOG_DIRECTORY_ENV, directory.path())
        .env("RUST_LOG", "info")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(MARKER));
    assert!(stdout.contains("sigterm"));
    assert!(!stdout.contains(APPLICATION_LOG_MARKER));
    let application_log = read_log_file_set(directory.path(), APPLICATION_LOG_FILE_PREFIX);
    assert!(application_log.contains(MARKER));
    assert!(application_log.contains(APPLICATION_LOG_MARKER));
}

#[test]
fn oauth_recovery_switch_controls_only_its_dedicated_file() {
    const OAUTH_ENABLED_ENV: &str = "CPR_LOGGING_TEST_OAUTH_ENABLED";
    const APPLICATION_ENABLED_ENV: &str = "CPR_LOGGING_TEST_APPLICATION_ENABLED";
    const TOKEN: &str = "synthetic-oauth-token-must-stay-in-recovery-file";
    if env::var_os(CHILD_PROCESS_ENV).is_some() {
        let mut config =
            logging_config(PathBuf::from(env::var_os(LOG_DIRECTORY_ENV).unwrap()), true);
        config.logging.oauth_recovery = env::var(OAUTH_ENABLED_ENV).unwrap() == "true";
        config.logging.file.enabled = env::var(APPLICATION_ENABLED_ENV).unwrap() == "true";
        config.logging.stdout = true;
        with_logging(config, || {
            let _request = tracing::info_span!("request").entered();
            tracing::debug!(target: APPLICATION_LOG_TARGET, marker = APPLICATION_LOG_MARKER);
            tracing::info!(target: OAUTH_RECOVERY_LOG_TARGET, access_token = TOKEN);
            tracing::info!(target: REQUEST_DUMP_LOG_TARGET, marker = REQUEST_DUMP_LOG_MARKER);
        });
        return;
    }
    for application_enabled in [false, true] {
        for oauth_enabled in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let output = Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "logging::oauth_recovery_switch_controls_only_its_dedicated_file",
                    "--nocapture",
                ])
                .env(CHILD_PROCESS_ENV, "1")
                .env(LOG_DIRECTORY_ENV, directory.path())
                .env(OAUTH_ENABLED_ENV, oauth_enabled.to_string())
                .env(APPLICATION_ENABLED_ENV, application_enabled.to_string())
                .env(
                    "RUST_LOG",
                    "info,oauth_recovery=trace,request_dump=trace,[request]=debug",
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(!stdout.contains(TOKEN));
            assert!(!stdout.contains(REQUEST_DUMP_LOG_MARKER));
            assert!(!String::from_utf8_lossy(&output.stderr).contains(TOKEN));
            assert_eq!(
                log_file_set_exists(directory.path(), OAUTH_RECOVERY_LOG_FILE_PREFIX),
                oauth_enabled
            );
            assert_eq!(
                log_file_set_exists(directory.path(), APPLICATION_LOG_FILE_PREFIX),
                application_enabled
            );
            if oauth_enabled {
                assert!(
                    read_log_file_set(directory.path(), OAUTH_RECOVERY_LOG_FILE_PREFIX)
                        .contains(TOKEN)
                );
            }
            if application_enabled {
                let body = read_log_file_set(directory.path(), APPLICATION_LOG_FILE_PREFIX);
                assert!(body.contains(APPLICATION_LOG_MARKER));
                assert!(!body.contains(TOKEN));
                assert!(!body.contains(REQUEST_DUMP_LOG_MARKER));
            } else {
                assert!(stdout.contains(APPLICATION_LOG_MARKER));
            }
            let dump = read_log_file_set(directory.path(), REQUEST_DUMP_LOG_FILE_PREFIX);
            assert!(dump.contains(REQUEST_DUMP_LOG_MARKER));
            assert!(!dump.contains(TOKEN));
        }
    }
}

#[test]
fn disabled_target_queries_do_not_drop_application_warnings() {
    if env::var_os(CHILD_PROCESS_ENV).is_some() {
        let mut config = logging_config(
            PathBuf::from(env::var_os(LOG_DIRECTORY_ENV).unwrap()),
            false,
        );
        config.logging.level = "info".to_owned();
        config.logging.oauth_recovery = false;
        with_logging(config, || {
            fn warning(index: u64) {
                tracing::warn!(target: APPLICATION_LOG_TARGET, disabled_target_probe_index = index);
            }
            warning(0);
            let dump_enabled =
                tracing::enabled!(target: REQUEST_DUMP_LOG_TARGET, tracing::Level::INFO);
            warning(1);
            let recovery_enabled =
                tracing::enabled!(target: OAUTH_RECOVERY_LOG_TARGET, tracing::Level::INFO);
            warning(2);
            // log 桥接器直接询问 dispatcher，禁用的 SQL 日志不会跟随一条事件
            let query = tracing::callsite! {
                name: "query",
                kind: tracing::metadata::Kind::EVENT,
                target: "sqlx::query",
                level: tracing::Level::DEBUG,
                fields:
            };
            tracing::dispatcher::get_default(|dispatch| {
                dispatch.enabled(tracing::callsite::Callsite::metadata(query))
            });
            warning(3);
            assert!(!dump_enabled);
            assert!(!recovery_enabled);
        });
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "logging::disabled_target_queries_do_not_drop_application_warnings",
            "--nocapture",
        ])
        .env(CHILD_PROCESS_ENV, "1")
        .env(LOG_DIRECTORY_ENV, directory.path())
        .env("RUST_LOG", "info")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let log = read_log_file_set(directory.path(), APPLICATION_LOG_FILE_PREFIX);
    let indices = log
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter_map(|row| row["fields"]["disabled_target_probe_index"].as_u64())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(indices, std::collections::BTreeSet::from([0, 1, 2, 3]));
}

fn write_sensitive_logs(directory: PathBuf, request_dump: bool) {
    with_file_logging(directory, request_dump, || {
        tracing::info!(
            target: APPLICATION_LOG_TARGET,
            marker = APPLICATION_LOG_MARKER,
            "application file test record"
        );
        tracing::info!(
            target: OAUTH_RECOVERY_LOG_TARGET,
            provider = OAUTH_RECOVERY_PROVIDER,
            marker = OAUTH_RECOVERY_LOG_MARKER,
            "OAuth recovery test record"
        );
        tracing::info!(
            target: REQUEST_DUMP_LOG_TARGET,
            marker = REQUEST_DUMP_LOG_MARKER,
            authorization = REQUEST_DUMP_SECRET,
            "request dump test record"
        );
    });
}

fn with_file_logging(directory: PathBuf, request_dump: bool, write: impl FnOnce()) {
    with_logging(logging_config(directory, request_dump), write);
}

fn with_logging(config: HostConfig, write: impl FnOnce()) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("create logging runtime");
    let bundle = runtime
        .block_on(gateway_host::initialize(config))
        .expect("initialize logging");
    write();
    drop(bundle);
}

fn logging_config(directory: PathBuf, request_dump: bool) -> HostConfig {
    HostConfig {
        timezone: env::var(LOG_TIMEZONE_ENV)
            .ok()
            .map(|value| value.parse().unwrap())
            .unwrap_or_default(),
        listen: ListenConfig {
            host: "127.0.0.1".to_owned(),
            port: 8080,
        },
        runtime_data_dir: PathBuf::from("/tmp/runtime-data"),
        logging: LoggingConfig {
            level: "off".to_owned(),
            stdout: false,
            file: FileLoggingConfig {
                enabled: true,
                directory,
                retention_days: 7,
                max_file_size_mb: 1,
                queue_capacity: 4096,
                queue_size_mb: 64,
                async_compression: false,
                async_rotation: false,
            },
            oauth_recovery: true,
            request_dump,
            request_dump_ingress: true,
            request_dump_retention_days: 1.0,
        },
        system_update: SystemUpdateConfig::default(),
        worker_shutdown_timeout_seconds: 30,
    }
}

fn read_log_file_set(directory: &Path, file_prefix: &str) -> String {
    let mut files = fs::read_dir(directory)
        .expect("read log directory")
        .map(|entry| entry.expect("read log entry").path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with(file_prefix)
                        && (name.ends_with(".log") || name.ends_with(".log.gz"))
                })
        })
        .collect::<Vec<_>>();
    files.sort();

    assert!(!files.is_empty(), "expected log file set {file_prefix}");
    files
        .into_iter()
        .map(|path| {
            if path.extension().is_some_and(|extension| extension == "gz") {
                let mut body = String::new();
                flate2::read::GzDecoder::new(fs::File::open(path).expect("open archive"))
                    .read_to_string(&mut body)
                    .expect("read complete archive");
                body
            } else {
                fs::read_to_string(path).expect("read log file")
            }
        })
        .collect()
}

fn log_file_set_exists(directory: &Path, file_prefix: &str) -> bool {
    fs::read_dir(directory)
        .expect("read log directory")
        .filter_map(Result::ok)
        .any(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name.starts_with(file_prefix)
                    && (name.ends_with(".log") || name.ends_with(".log.gz"))
            })
        })
}

fn json_target_field(target: &str) -> String {
    format!(r#""target":"{target}""#)
}

#[test]
fn deployment_timezone_controls_log_timestamp_and_file_date() {
    for name in ["Asia/Shanghai", "UTC", "America/New_York", "Asia/Kathmandu"] {
        let directory = tempfile::tempdir().unwrap();
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "logging::sensitive_file_logging_is_separate_and_overrides_global_log_level",
            ])
            .env(CHILD_PROCESS_ENV, "1")
            .env(LOG_DIRECTORY_ENV, directory.path())
            .env(LOG_TIMEZONE_ENV, name)
            .env(REQUEST_DUMP_ENABLED_ENV, "true")
            .env("RUST_LOG", "off,logging_test_application=info")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let timezone: gateway_core::time::DeploymentTimeZone = name.parse().unwrap();
        for prefix in [
            APPLICATION_LOG_FILE_PREFIX,
            OAUTH_RECOVERY_LOG_FILE_PREFIX,
            REQUEST_DUMP_LOG_FILE_PREFIX,
        ] {
            let body = read_log_file_set(directory.path(), prefix);
            let record: serde_json::Value =
                serde_json::from_str(body.lines().next().unwrap()).unwrap();
            let timestamp =
                chrono::DateTime::parse_from_rfc3339(record["timestamp"].as_str().unwrap())
                    .unwrap();
            assert_eq!(
                timestamp.to_rfc3339(),
                timezone.local(timestamp.to_utc()).to_rfc3339()
            );
            let path = directory.path().join(format!(
                "{prefix}{}.log",
                timezone.local(timestamp.to_utc()).date_naive()
            ));
            assert!(path.exists(), "{name}: {}", path.display());
        }
    }
}
