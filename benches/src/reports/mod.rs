//! 只记录场景参数、统计与判定结果。性能阈值用于提示复测，正确性独立判定。

use crate::scenarios::Scenario;
use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;
use std::{fmt::Write, fs, path::Path};

mod comparison;
pub(crate) use comparison::changes;

fn format_metric(v: &Value) -> String {
    if let Some(count) = v.as_u64() {
        return count.to_string();
    }
    v.as_f64().map_or_else(
        || "—".to_owned(),
        |n| {
            if n.abs() < 0.001 {
                format!("{n:.7}")
            } else {
                format!("{n:.3}")
            }
        },
    )
}

pub(super) fn save(path: &Path, data: &Value) -> Result<()> {
    let verdict = if data["passed"] == true {
        "通过"
    } else {
        "未通过"
    };
    let mut md = format!(
        "# 网关基准 · {}\n\n正确性检查{verdict}。工具版本 `{}`，{} / {}，{} 个逻辑 CPU。\n",
        data["suite"].as_str().unwrap(),
        data["revision"].as_str().unwrap(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        data["logical_cpus"]
    );
    if let Some(source) = data["backend_revision"].as_str() {
        writeln!(md, "\n测量使用的后端源码 `{source}`。")?;
    }
    if let Some(gateway) = data["gateway"].as_str() {
        writeln!(md, "\n请求测量使用的网关 `{gateway}`。")?;
    }
    for (layer, title) in [
        ("core", "Core"),
        ("database", "数据存储"),
        ("stdio", "插件 stdio"),
        ("request", "请求链路"),
    ] {
        if let Some(rows) = data[layer]["results"].as_array() {
            if rows.is_empty() {
                continue;
            }
            writeln!(
                md,
                "\n## {title}\n\n| 场景 | 数据集 | P50 ms | P95 ms | P99 ms | 成功/秒 | 首帧 P95 ms | 字节/次 |\n|---|---|---:|---:|---:|---:|---:|---:|"
            )?;
            for r in rows {
                writeln!(
                    md,
                    "| {} | {} | {} | {} | {} | {} | {} | {} |",
                    r["scenario"].as_str().unwrap_or("—"),
                    match layer {
                        "core" => data["plan"]["size"].as_str().unwrap_or("—"),
                        "request" if data["suite"] == "middleware" =>
                            r["dataset"].as_str().unwrap_or("—"),
                        "request" if Scenario::deserialize(&r["scenario"])?.is_plugin() => "样例",
                        "request" if data["plan"]["websocket_upstream"] == true => "WS 上游",
                        "request" => "HTTP 上游",
                        _ => r["dataset"].as_str().unwrap_or("—"),
                    },
                    format_metric(&r["p50_ms"]),
                    format_metric(&r["p95_ms"]),
                    format_metric(&r["p99_ms"]),
                    format_metric(&r["rps"]),
                    format_metric(&r["first_frame_p95_ms"]),
                    format_metric(&r["bytes_per_op"])
                )?;
            }
            if layer == "request" && data["suite"] == "middleware" {
                writeln!(
                    md,
                    "\n## 中间件核验\n\n| 矩阵项 | 通过 | 网关 RSS 峰值 KiB | 插件 RSS 峰值 KiB | 处理器分配 B/请求 | 调用 | 取消 | 更新 | 排空确认 ms |\n|---|---|---:|---:|---:|---:|---:|---:|---:|"
                )?;
                for row in rows {
                    let plugin = &row["middleware"];
                    writeln!(
                        md,
                        "| {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                        row["dataset"].as_str().unwrap_or("—"),
                        row["passed"],
                        format_metric(&row["resources"]["peak_rss_kib"]),
                        format_metric(&row["resources"]["peak_plugin_rss_kib"]),
                        format_metric(&plugin["handler_allocated_bytes_per_request"]),
                        format_metric(&plugin["calls"]),
                        format_metric(&plugin["cancelled"]),
                        format_metric(&plugin["updates"]),
                        format_metric(&plugin["drain_ms"])
                    )?;
                }
                if let Some(sse) = rows.iter().find(|row| row["dataset"] == "sse100") {
                    writeln!(
                        md,
                        "\n100 路 SSE 首 Token P95 为 {} ms，无插件对照 {} ms，差值 {} ms。",
                        format_metric(&sse["first_token_p95_ms"]),
                        format_metric(&sse["first_token_baseline_p95_ms"]),
                        format_metric(&sse["first_token_delta_p95_ms"]),
                    )?;
                }
                writeln!(
                    md,
                    "\n字节/次为 SDK 双向管道传输总量除以发包数。timeout 的成功指按预期收到中间件错误。"
                )?;
            }
            if layer == "stdio" {
                stdio_waits(&mut md, &data[layer], rows)?;
                for row in rows {
                    match row["scenario"].as_str() {
                        Some("mixed_small") => writeln!(
                            md,
                            "\n混合负载下的小请求 P99 为纯小请求的 {} 倍，样本 {} 个。",
                            format_metric(&row["p99_ratio"]),
                            row["samples"]
                        )?,
                        Some("cancel_ack") => writeln!(
                            md,
                            "\n插件已确认 {} 次取消。表中延迟从取消入队算到宿主收到确认。",
                            row["acknowledged"]
                        )?,
                        Some("streams") => writeln!(
                            md,
                            "\n{} 路并发流首帧 P99 为 {} ms，结束后剩余 {} 路。",
                            row["active_streams"],
                            format_metric(&row["first_frame_p99_ms"]),
                            row["remaining_streams"]
                        )?,
                        _ => {}
                    }
                }
            }
        }
    }
    if let Some(totals) = data["request"]["totals"].as_object() {
        let request = &data["request"];
        for stage in ["warmups", "results"] {
            for row in request[stage]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| row["passed"] == false)
            {
                writeln!(
                    md,
                    "\n{stage} · {} 校验失败 `{}`，错误分类 `{}`",
                    row["scenario"], row["problems"], row["errors"]
                )?;
            }
        }
        let resources = &request["resources"];
        writeln!(
            md,
            "\n网关采样峰值为 {} KiB RSS、{} 个文件描述符。",
            format_metric(&resources["peak_rss_kib"]),
            format_metric(&resources["peak_fds"])
        )?;
        writeln!(
            md,
            "\n整轮排空后汇总（含预热）\n\n```json\n{}\n```",
            serde_json::to_string_pretty(totals)?
        )?;
    }
    if let Some(c) = data.get("comparison") {
        writeln!(
            md,
            "\n## 跨版本请求对照\n\n基线 `{}`，目标 `{}`。取各轮中位数，性能提示不影响正确性判定。",
            c["base"].as_str().unwrap(),
            c["head"].as_str().unwrap()
        )?;
        if c["passed"] == false {
            writeln!(
                md,
                "\n正确性校验失败，已中止对照。请检查 report.json 最后一轮的预热、请求结果和账本。"
            )?;
        }
        if let Some(rows) = c["changes"].as_array() {
            writeln!(
                md,
                "\n| 场景 | 指标 | 基线 | 目标 | 变化 % | 提示 |\n|---|---|---:|---:|---:|---|"
            )?;
            for r in rows {
                writeln!(
                    md,
                    "| {} | {} | {} | {} | {} | {} |",
                    r["scenario"].as_str().unwrap(),
                    r["metric"].as_str().unwrap(),
                    format_metric(&r["base"]),
                    format_metric(&r["head"]),
                    format_metric(&r["delta_percent"]),
                    r["level"].as_str().unwrap()
                )?;
            }
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::create_dir(path)?;
    fs::write(path.join("report.json"), serde_json::to_vec_pretty(data)?)?;
    fs::write(path.join("report.md"), md)?;
    println!("{}", path.display());
    Ok(())
}

fn stdio_waits(md: &mut String, data: &Value, rows: &[Value]) -> std::fmt::Result {
    match data["call_chunk_bytes"].as_u64() {
        Some(0) => writeln!(md, "\nCall 分片已关闭。")?,
        Some(bytes) => writeln!(md, "\nCall 分片协商上限为 {bytes} 字节。")?,
        None => writeln!(md, "\nCall 分片协商结果未知。")?,
    }
    writeln!(
        md,
        "\n| 场景 | 数据集 | 顺序锁等待 P99 μs | 额度等待 P99 μs | 排队至首写 P99 μs |\n|---|---|---:|---:|---:|"
    )?;
    for row in rows.iter().filter(|r| r.get("queue_p99_us").is_some()) {
        writeln!(
            md,
            "| {} | {} | {} | {} | {} |",
            row["scenario"].as_str().unwrap_or("—"),
            row["dataset"].as_str().unwrap_or("—"),
            format_metric(&row["order_wait_p99_us"]),
            format_metric(&row["budget_wait_p99_us"]),
            format_metric(&row["queue_p99_us"]),
        )?;
    }
    Ok(())
}
