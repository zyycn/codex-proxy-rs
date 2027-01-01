//! 网关命令行入口，选择启动模式并创建异步运行时

use std::{
    error::Error,
    io::{self, Write},
    process::ExitCode,
};

use provider_openai::ensure_rustls_provider;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode, Box<dyn Error + Send + Sync>> {
    ensure_rustls_provider();
    let mut arguments = gateway_host::system_update::startup_arguments()?;
    let command = arguments
        .next()
        .map(|value| {
            value
                .into_string()
                .map_err(|_| invalid_cli("command must be UTF-8"))
        })
        .transpose()?;
    match command.as_deref() {
        None | Some("serve") => {
            use codex_proxy_rs::bootstrap::Role;
            let role = match arguments.next() {
                None => Role::All,
                Some(flag) if flag == "--role" => {
                    match arguments.next().as_deref().and_then(|arg| arg.to_str()) {
                        Some("all") => Role::All,
                        Some("gateway") => Role::Gateway,
                        Some("worker") => Role::Worker,
                        _ => return Err(invalid_cli("expected --role all|gateway|worker").into()),
                    }
                }
                Some(_) => {
                    return Err(invalid_cli("expected serve [--role all|gateway|worker]").into());
                }
            };
            reject_extra_arguments(arguments)?;
            runtime()?.block_on(codex_proxy_rs::bootstrap::run(role))?;
            Ok(ExitCode::SUCCESS)
        }
        Some("cluster") => {
            use codex_proxy_rs::bootstrap::cluster_config;
            use gateway_store::{CoordinationStatus, RedisRecoveryError};

            let action = arguments.next();
            reject_extra_arguments(arguments)?;
            match action.as_deref().and_then(|arg| arg.to_str()) {
                Some("check") => {
                    let status = runtime()?.block_on(cluster_config()?.check())?;
                    let (marker, code) = match status {
                        CoordinationStatus::Matching => ("matching", ExitCode::SUCCESS),
                        CoordinationStatus::Missing => ("missing", ExitCode::FAILURE),
                        CoordinationStatus::Mismatch => ("mismatch", ExitCode::FAILURE),
                    };
                    println!("marker={marker}");
                    Ok(code)
                }
                Some("recover-empty-redis") => {
                    match runtime()?.block_on(cluster_config()?.recover_empty_redis()) {
                        Ok(()) => {
                            println!("marker=restored");
                            Ok(ExitCode::SUCCESS)
                        }
                        Err(RedisRecoveryError::Rejected(error)) => Err(error.into()),
                        Err(error @ RedisRecoveryError::Unconfirmed(_)) => {
                            eprintln!(
                                "{error}\nKeep writers isolated. Run `codex-proxy-rs cluster check` against the same target. Do not retry recovery."
                            );
                            Ok(ExitCode::FAILURE)
                        }
                    }
                }
                _ => Err(invalid_cli("expected cluster check|recover-empty-redis").into()),
            }
        }
        Some("migrate") => {
            use codex_proxy_rs::bootstrap::migration_config;
            use gateway_store::{MigrationCheck, MigrationMode};

            let option = arguments.next();
            reject_extra_arguments(arguments)?;
            match option.as_deref() {
                None => runtime()?.block_on(migration_config()?.migrate(MigrationMode::Full))?,
                Some(flag) if flag == "--rolling" => {
                    runtime()?.block_on(migration_config()?.migrate(MigrationMode::Rolling))?;
                }
                Some(flag) if flag == "--check" => {
                    match runtime()?.block_on(migration_config()?.check())? {
                        MigrationCheck::Current { version } => {
                            println!("schema=current database={version} target={version}")
                        }
                        MigrationCheck::Rolling { database, target } => {
                            println!("schema=rolling database={database} target={target}")
                        }
                        MigrationCheck::Rollback { database, target } => {
                            println!("schema=rollback database={database} target={target}")
                        }
                    }
                }
                Some(_) => return Err(invalid_cli("expected migrate [--check|--rolling]").into()),
            }
            Ok(ExitCode::SUCCESS)
        }
        Some("help" | "--help" | "-h") => {
            reject_extra_arguments(arguments)?;
            println!(
                "Usage: codex-proxy-rs [serve [--role all|gateway|worker]]
       codex-proxy-rs migrate [--check|--rolling]
       codex-proxy-rs cluster check|recover-empty-redis
       codex-proxy-rs plugin <instance-id> <command> [options]

  cluster check                Verify the existing coordination marker without writing
  cluster recover-empty-redis  Restore only the marker after isolating writers and draining leases
  migrate --check              Check the cluster database schema without writing
  migrate --rolling            Apply an explicitly compatible migration batch
  --help                       Show help without loading configuration
  --version                    Show version
  plugin --help                List enabled plugin commands without starting HTTP"
            );
            Ok(ExitCode::SUCCESS)
        }
        Some("--version" | "-V") => {
            reject_extra_arguments(arguments)?;
            println!(
                "{}",
                option_env!("CPR_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
            );
            Ok(ExitCode::SUCCESS)
        }
        Some("plugin") => {
            let arguments = arguments
                .map(|value| {
                    value
                        .into_string()
                        .map_err(|_| invalid_cli("plugin arguments must be UTF-8"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut arguments = arguments.into_iter();
            let instance_id = arguments
                .next()
                .filter(|value| !matches!(value.as_str(), "--help" | "-h"));
            let name = arguments
                .next()
                .filter(|value| !matches!(value.as_str(), "--help" | "-h"));
            if instance_id.is_none() && name.is_some() {
                return Err(invalid_cli("unexpected plugin help arguments").into());
            }
            let output = runtime()?.block_on(codex_proxy_rs::bootstrap::plugin_command(
                codex_proxy_rs::bootstrap::PluginCommand {
                    instance_id,
                    name,
                    arguments: arguments.collect(),
                },
            ))?;
            io::stdout().lock().write_all(output.stdout.as_bytes())?;
            io::stderr().lock().write_all(output.stderr.as_bytes())?;
            Ok(ExitCode::from(output.exit_code))
        }
        Some(_) => Err(invalid_cli(
            "unknown command; expected serve, cluster, migrate, plugin, or --help",
        )
        .into()),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, io::Error> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
}

fn reject_extra_arguments(mut arguments: impl Iterator) -> Result<(), io::Error> {
    if arguments.next().is_some() {
        return Err(invalid_cli("too many arguments"));
    }
    Ok(())
}

fn invalid_cli(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
