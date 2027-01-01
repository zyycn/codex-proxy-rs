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

/// 临时目录须为本实例独占，跨进程重启保留。后续进程只转述首轮结果。
fn verify_once(role: codex_proxy_rs::bootstrap::Role) -> ExitCode {
    use codex_proxy_rs::bootstrap::BootstrapError;
    use std::io::Read;
    let path = std::env::temp_dir().join("cpr-verify.once");
    let mut receipt = match std::fs::File::create_new(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let mut bytes = [0; 2];
            if path
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_file() && meta.len() == 1)
                && std::fs::File::open(path)
                    .and_then(|mut file| file.read(&mut bytes))
                    .ok()
                    == Some(1)
                && matches!(bytes[0], 41..=48 | 50..=69)
            {
                return ExitCode::from(bytes[0] + 50);
            }
            return ExitCode::from(49);
        }
        Err(_) => return ExitCode::from(49),
    };
    let Ok(rt) = runtime() else {
        return ExitCode::from(49);
    };
    let code = match rt.block_on(codex_proxy_rs::bootstrap::run(role)) {
        Ok(()) => return ExitCode::SUCCESS,
        Err(BootstrapError::ClusterCheck(code)) => code,
        Err(_) => 48,
    };
    if receipt.write_all(&[code]).is_err() {
        return ExitCode::from(49);
    }
    ExitCode::from(code)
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
            if std::env::var_os("CPR_VERIFY_CLUSTER").is_some() {
                return Ok(verify_once(role));
            }
            runtime()?.block_on(codex_proxy_rs::bootstrap::run(role))?;
            Ok(ExitCode::SUCCESS)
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
                "Usage: codex-proxy-rs [serve [--role all|gateway|worker]]\n       codex-proxy-rs migrate [--check|--rolling]\n       codex-proxy-rs plugin <instance-id> <command> [options]\n\n  migrate --check    Check the cluster database schema without writing\n  migrate --rolling  Apply an explicitly compatible migration batch\n  --help     Show help without loading configuration\n  --version  Show version\n  plugin --help  List enabled plugin commands without starting HTTP"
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
        Some(_) => {
            Err(invalid_cli("unknown command; expected serve, migrate, plugin, or --help").into())
        }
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
