//! 场景名称、传输约束和 TOML 选项必须在启动服务之前校验。

use super::{cli, rejects};
use std::fs;

#[test]
fn invalid_scenarios_and_load_parameters_are_rejected() {
    for (args, message) in [
        (["request", "--scenarios", "admin"], "场景无效"),
        (["request", "--scenarios", "ws,ws"], "场景重复"),
        (["request", "--scenarios", "retry,sse"], "换号场景"),
        (["request", "--scenarios", "plugin-job"], "插件场景必须提供"),
        (
            ["request", "--disconnect-rate", "0.1"],
            "断连只用于流式场景",
        ),
        (["soak", "--duration", "0s"], "请设置正请求数"),
        (["database", "--rows", "999"], "数据库规模"),
        (["stdio", "--iterations", "0"], "stdio 轮数"),
        (["stdio", "--iterations", "1001"], "stdio 轮数"),
        (["stdio", "--concurrency", "1"], "stdio 并发"),
        (["stdio", "--concurrency", "17"], "stdio 并发"),
        (["core", "--size", "huge"], "无效的 Core 规模"),
    ] {
        rejects(cli().args(args), message);
    }
}

#[test]
fn config_cannot_silently_force_a_websocket_chain_to_http() {
    let work = tempfile::tempdir().unwrap();
    let config = work.path().join("request.toml");
    fs::write(
        &config,
        r#"scenarios = ["sse"]
concurrency = 1
requests = 1
websocket_upstream = false
"#,
    )
    .unwrap();
    for scenario in ["ws", "mixed"] {
        rejects(
            cli()
                .args(["request", "--config"])
                .arg(&config)
                .args(["--scenarios", scenario]),
            "需要 WebSocket 上游",
        );
    }
    fs::write(&config, "unknown_option = 10").unwrap();
    rejects(
        cli().args(["request", "--config"]).arg(config),
        "unknown_option",
    );
}

#[test]
fn middleware_rejects_external_plugins_and_ambiguous_cases() {
    rejects(cli().args(["middleware", "--plugin", "unused"]), "基准自带");
    rejects(
        cli().args(["middleware", "--cases", "one,one"]),
        "矩阵项重复",
    );
    rejects(
        cli().args(["request", "--scenarios", "middleware-timeout"]),
        "超时校验仅用于",
    );
}
