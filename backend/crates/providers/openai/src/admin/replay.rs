//! 比较 OpenAI Responses 最终出站的缓存键和可核实的历史前缀

use gateway_admin::model::observability::{ReplayAttempt, ReplayComparison, ReplayHistory};
use serde_json::Value;

pub(super) fn compare(before: &ReplayAttempt, first: &ReplayAttempt) -> ReplayComparison {
    let (Some(before), Some(first)) = (
        before.unique_event("provider.request.outbound"),
        first.unique_event("provider.request.outbound"),
    ) else {
        return ReplayComparison::default();
    };
    ReplayComparison {
        cache_key_equal: cache_key_equal(before, first),
        history: history_comparison(before, first),
    }
}

fn cache_key_equal(before: &Value, first: &Value) -> Option<bool> {
    let a = before["fields"].get("prompt_cache_key")?;
    let b = first["fields"].get("prompt_cache_key")?;
    match (a.is_null(), b.is_null()) {
        (true, true) => None,
        (false, false) => Some(a["sha256"].as_str()? == b["sha256"].as_str()?),
        _ => Some(false),
    }
}

fn history_comparison(before: &Value, first: &Value) -> Option<ReplayHistory> {
    // 增量只包含尾部，首块不能代表完整历史
    if !before["fields"].get("previous_response_id")?.is_null()
        || !first["fields"].get("previous_response_id")?.is_null()
    {
        return None;
    }
    for (field, change) in [
        ("instructions", ReplayHistory::Instructions),
        ("tools", ReplayHistory::Tools),
    ] {
        let a = before["fields"].get(field)?;
        let b = first["fields"].get(field)?;
        if [a, b]
            .iter()
            .any(|v| !v.is_null() && !v["sha256"].is_string())
        {
            return None;
        }
        if a != b {
            return Some(change);
        }
    }
    compare_input(&before["input"], &first["input"])
}

fn compare_input(before: &Value, replay: &Value) -> Option<ReplayHistory> {
    let count = usize::try_from(before["items"].as_u64()?).ok()?;
    let replay_count = usize::try_from(replay["items"].as_u64()?).ok()?;
    if count == replay_count
        && before["fingerprint"]["sha256"].as_str()? == replay["fingerprint"]["sha256"].as_str()?
    {
        return Some(ReplayHistory::Equal);
    }
    let common = count.min(replay_count);
    let mut compared = 0;
    for (index, (a, b)) in before["itemHashes"]
        .as_array()?
        .iter()
        .zip(replay["itemHashes"].as_array()?)
        .take(common)
        .enumerate()
    {
        if a["sha256"].as_str()? != b["sha256"].as_str()? {
            return Some(
                match (
                    before["itemKinds"][index].as_str(),
                    replay["itemKinds"][index].as_str(),
                ) {
                    (Some("tool_result"), Some("tool_result")) => ReplayHistory::ToolResult,
                    (Some("message"), Some("message")) => ReplayHistory::Message,
                    _ => ReplayHistory::Input,
                },
            );
        }
        compared += 1;
    }
    if compared < common {
        let size = usize::try_from(before["blockSize"].as_u64()?).ok()?;
        if size == 0 || before["blockSize"] != replay["blockSize"] {
            return None;
        }
        // 只比较两端边界相同的完整块，追加消息会改变原末块的长度
        for block in compared / size..common / size {
            if before["blockHashes"][block]["sha256"].as_str()?
                != replay["blockHashes"][block]["sha256"].as_str()?
            {
                return Some(ReplayHistory::Input);
            }
            compared = (block + 1) * size;
        }
    }
    if compared != common {
        return None;
    }
    Some(if replay_count < count {
        ReplayHistory::Input
    } else {
        ReplayHistory::Equal
    })
}
