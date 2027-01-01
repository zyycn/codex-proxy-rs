//! 插件开发工具的命令分派、参数错误与退出状态

mod package;
mod project;
mod publish;
mod report;

use std::{env, process::ExitCode};

use clap::{CommandFactory, Parser, Subcommand};

use report::{Failure, Outcome, Report};

const MAXIMUM_COMPRESSED_BYTES: u64 = 32 * 1024 * 1024;
const MAXIMUM_EXPANDED_BYTES: u64 = 128 * 1024 * 1024;
const MAXIMUM_MANIFEST_BYTES: u64 = 64 * 1024;

#[derive(Parser)]
#[command(name = "cpr-plugin", version, about = "Codex Proxy 插件开发工具")]
struct Cli {
    /// 以单个 JSON 对象报告结果、未验证项和诊断
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 只读检查作者清单，可同时校验打包输入
    Check(package::CheckArgs),
    /// 在受信工程中运行锁定依赖的 Rust 测试
    Test(project::TestArgs),
    /// 运行受信工程的本地联调入口
    Dev(project::DevArgs),
    /// 校验清单并打包已编译的插件
    Package(package::PackageArgs),
    /// 预检制品或明确确认后创建 GitHub Release
    Publish(publish::Args),
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return argument_error(error),
    };
    let (command, result) = match cli.command {
        Commands::Check(args) => ("check", package::check(args)),
        Commands::Test(args) => ("test", project::test(args)),
        Commands::Dev(args) => ("dev", project::dev(args)),
        Commands::Package(args) => ("package", package::run(args)),
        Commands::Publish(args) => ("publish", publish::run(args)),
    };
    let status = if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    };
    report::emit(Some(command), result, cli.json);
    status
}

fn argument_error(error: clap::Error) -> ExitCode {
    if !error.use_stderr() {
        let _ = error.print();
        return ExitCode::SUCCESS;
    }
    // 解析失败时还没有 Cli，不能直接回显可能包含请求正文的参数
    let args = || env::args_os().skip(1).take_while(|arg| arg != "--");
    if args().any(|arg| arg == "--json") {
        let cli = Cli::command();
        let command = args()
            .find(|arg| arg != "--json")
            .and_then(|arg| cli.find_subcommand(arg))
            .map(clap::Command::get_name);
        let help = command.map_or_else(
            || "cpr-plugin --help".into(),
            |name| format!("cpr-plugin {name} --help"),
        );
        let failure = Failure::new("invalid_arguments", "命令参数有误")
            .hint(format!("请运行 {help} 核对参数"));
        report::emit(command, Err(failure), true);
    } else {
        let _ = error.print();
    }
    ExitCode::from(2)
}
