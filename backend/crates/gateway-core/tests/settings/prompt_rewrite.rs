//! 预览与转发共享匹配语义，配置编译错误不进入运行快照

use gateway_core::{
    identity::ProviderKind,
    settings::prompt_rewrite::{CompiledPromptRewrite, PromptRewriteRule},
};
use serde_json::json;

fn rule(mode: &str, pattern: &str, replacement: &str) -> PromptRewriteRule {
    serde_json::from_value(json!({
        "name": "测试规则", "matchMode": mode, "pattern": pattern,
        "replacement": replacement, "providers": []
    }))
    .unwrap()
}

#[test]
fn prompt_rewrite_preview_and_runtime_share_captures_flags_and_prefix_semantics() {
    for (mode, pattern, replacement, input, expected, matched) in [
        (
            "regex",
            r"(?is)you are (?<agent>\w+).*?END",
            "Agent: ${agent} / $1 / $$",
            "You are DSH\nbody\nEND\n用户内容",
            "Agent: DSH / DSH / $\n用户内容",
            true,
        ),
        (
            "regex",
            r"(?m)^DSH|Other",
            "New",
            "Before\nDSH",
            "Before\nDSH",
            false,
        ),
        (
            "regex",
            r"DSH|Other",
            "New",
            "Before Other",
            "Before Other",
            false,
        ),
        (
            "regex",
            r"^",
            "Start: ",
            "用户内容",
            "Start: 用户内容",
            true,
        ),
        (
            "regex",
            r"(?x)(DSH) # identity",
            "$1 revised",
            "DSH suffix",
            "DSH revised suffix",
            true,
        ),
        ("regex", r"(DSH)", "$1", "DSH suffix", "DSH suffix", true),
        ("prefix", "DSH.*", "$1", "DSH.* suffix", "$1 suffix", true),
        (
            "regex",
            r"(?s)DSH.*?END\n",
            "",
            "DSH\nidentity\nEND\n用户内容",
            "用户内容",
            true,
        ),
    ] {
        let rule = rule(mode, pattern, replacement);
        let preview = rule.preview(input).unwrap();
        assert_eq!(preview.matched, matched, "{pattern}");
        assert_eq!(preview.output, expected, "{pattern}");
        let compiled = CompiledPromptRewrite::new(vec![rule].into()).unwrap();
        let runtime = compiled
            .for_provider(&ProviderKind::new("antigravity").unwrap())
            .unwrap();
        let updated = runtime.replace_prefix(input);
        assert_eq!(updated.as_deref().unwrap_or(input), expected, "{pattern}");
        assert_eq!(updated.is_some(), expected != input);
    }
}

#[test]
fn prompt_rewrite_noop_first_match_stops_following_rules() {
    let compiled = CompiledPromptRewrite::new(
        vec![
            rule("regex", "(DSH)", "$1"),
            rule("prefix", "DSH", "Changed"),
        ]
        .into(),
    )
    .unwrap();
    let rules = compiled
        .for_provider(&ProviderKind::new("openai").unwrap())
        .unwrap();
    assert_eq!(rules.replace_prefix("DSH suffix"), None);
}

#[test]
fn prompt_rewrite_rejects_invalid_unsupported_and_oversized_regexes() {
    for pattern in ["[", "DSH)|Other(?:", r"(?=DSH)", r"(DSH)\1", "a{100000000}"] {
        let rule = rule("regex", pattern, "");
        assert!(rule.validate().is_err());
        assert!(rule.preview("DSH").is_err());
        assert!(CompiledPromptRewrite::new(vec![rule.clone()].into()).is_err());
    }
}

#[test]
fn repeated_validation_of_unchanged_rules_does_not_allocate() {
    for mode in ["prefix", "regex"] {
        let rule = rule(mode, "(DSH)", "$1 revised");
        rule.validate().unwrap();
        let allocations = allocation_counter::measure(|| rule.validate().unwrap());
        assert_eq!(allocations.count_total, 0, "{mode}");
    }
}

#[test]
fn prompt_rewrite_debug_hides_patterns_and_replacements() {
    let rule = rule("regex", "private-pattern", "private-replacement");
    let compiled = CompiledPromptRewrite::new(vec![rule.clone()].into()).unwrap();
    for diagnostic in [format!("{rule:?}"), format!("{compiled:?}")] {
        assert!(!diagnostic.contains("private-pattern"));
        assert!(!diagnostic.contains("private-replacement"));
    }
}
