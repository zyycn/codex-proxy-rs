//! 按目标上游索引并共享已编译规则，按配置顺序匹配系统提示词开头

use crate::identity::ProviderKind;
use regex_automata::{
    Anchored, Input,
    meta::{BuildError, Regex},
};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::{Arc, OnceLock},
};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptMatchMode {
    Prefix,
    Regex,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PromptRewriteRule {
    #[serde(deserialize_with = "nonempty_name")]
    name: String,
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(value_type = Vec<String>))]
    providers: BTreeSet<ProviderKind>,
    match_mode: PromptMatchMode,
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pattern: PromptPattern,
    replacement: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
struct PromptPattern {
    #[serde(deserialize_with = "nonempty_pattern")]
    text: String,
    // API、管理用例和持久化边界校验同一份不可变规则时，共用编译结果
    #[serde(skip)]
    regex: OnceLock<Result<Arc<Regex>, Box<BuildError>>>,
}

impl PromptPattern {
    fn regex(&self) -> Result<&Arc<Regex>, Box<BuildError>> {
        self.regex
            .get_or_init(|| Regex::new(&self.text).map(Arc::new).map_err(Box::new))
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl PartialEq for PromptPattern {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for PromptPattern {}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptRewritePreviewRequest {
    pub rule: PromptRewriteRule,
    pub text: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Clone, Serialize, Deserialize)]
pub struct PromptRewritePreviewResult {
    pub matched: bool,
    pub output: String,
}

impl PromptRewriteRule {
    fn compile(&self) -> Result<CompiledRule, Box<BuildError>> {
        Ok(CompiledRule {
            matcher: match self.match_mode {
                PromptMatchMode::Prefix => Matcher::Prefix(self.pattern.text.clone()),
                PromptMatchMode::Regex if self.replacement.contains('$') => {
                    Matcher::RegexCaptures(Arc::clone(self.pattern.regex()?))
                }
                PromptMatchMode::Regex => Matcher::Regex(Arc::clone(self.pattern.regex()?)),
            },
            replacement: self.replacement.clone(),
        })
    }

    pub fn validate(&self) -> Result<(), Box<BuildError>> {
        if self.match_mode == PromptMatchMode::Regex {
            self.pattern.regex()?;
        }
        Ok(())
    }

    pub fn preview(&self, text: &str) -> Result<PromptRewritePreviewResult, Box<BuildError>> {
        let compiled = self.compile()?;
        let result = compiled.replace_prefix(text);
        Ok(PromptRewritePreviewResult {
            matched: result.is_some(),
            output: result.unwrap_or(Cow::Borrowed(text)).into_owned(),
        })
    }
}

enum Matcher {
    Prefix(String),
    Regex(Arc<Regex>),
    RegexCaptures(Arc<Regex>),
}

struct CompiledRule {
    matcher: Matcher,
    replacement: String,
}

// 编译后的表达式和替换内容同样可能包含敏感提示词，不输出到诊断日志
impl fmt::Debug for CompiledRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledRule").finish_non_exhaustive()
    }
}

impl CompiledRule {
    fn replace_prefix<'a>(&self, text: &'a str) -> Option<Cow<'a, str>> {
        let (end, replacement) = match &self.matcher {
            Matcher::Prefix(pattern) => {
                text.strip_prefix(pattern)?;
                (pattern.len(), Cow::Borrowed(self.replacement.as_str()))
            }
            Matcher::RegexCaptures(regex) => {
                // 使用引擎的起始位置约束，不拼接表达式，避免分组与注释改变边界
                let mut captures = regex.create_captures();
                regex.captures(Input::new(text).anchored(Anchored::Yes), &mut captures);
                let matched = captures.get_match()?;
                let mut expanded = String::new();
                captures.interpolate_string_into(text, &self.replacement, &mut expanded);
                (matched.end(), Cow::Owned(expanded))
            }
            Matcher::Regex(regex) => (
                regex.find(Input::new(text).anchored(Anchored::Yes))?.end(),
                Cow::Borrowed(self.replacement.as_str()),
            ),
        };
        if text[..end] == *replacement {
            return Some(Cow::Borrowed(text));
        }
        let mut updated = match replacement {
            Cow::Owned(expanded) => expanded,
            Cow::Borrowed(literal) => {
                let mut updated = String::with_capacity(literal.len() + (text.len() - end));
                updated.push_str(literal);
                updated
            }
        };
        updated.push_str(&text[end..]);
        Some(Cow::Owned(updated))
    }
}

impl fmt::Debug for PromptRewriteRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PromptRewriteRule")
            .field("providers", &self.providers)
            .finish_non_exhaustive()
    }
}

fn nonempty_name<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let name = String::deserialize(de)?;
    if name.trim().is_empty() {
        return Err(serde::de::Error::custom("规则名称不能为空"));
    }
    Ok(name)
}

fn nonempty_pattern<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let pattern = String::deserialize(de)?;
    if pattern.is_empty() {
        return Err(serde::de::Error::custom("匹配文本不能为空"));
    }
    Ok(pattern)
}

#[derive(Debug)]
pub struct ProviderPromptRules {
    rules: Arc<[CompiledRule]>,
    global: Arc<BTreeSet<usize>>,
    scoped: BTreeSet<usize>,
}

impl ProviderPromptRules {
    pub fn replace_prefix(&self, text: &str) -> Option<String> {
        // 命中但内容未变化也必须终止，不能落到后续规则
        match self
            .global
            .union(&self.scoped)
            .map(|&index| &self.rules[index])
            .find_map(|rule| rule.replace_prefix(text))?
        {
            Cow::Borrowed(_) => None,
            Cow::Owned(updated) => Some(updated),
        }
    }
}

#[derive(Debug, Default)]
pub struct CompiledPromptRewrite {
    all: Option<Arc<ProviderPromptRules>>,
    by_provider: BTreeMap<ProviderKind, Arc<ProviderPromptRules>>,
}

impl CompiledPromptRewrite {
    pub fn new(rules: Arc<[PromptRewriteRule]>) -> Result<Self, Box<BuildError>> {
        let mut global = BTreeSet::new();
        let mut scoped = BTreeMap::<_, BTreeSet<_>>::new();
        for (index, rule) in rules.iter().enumerate() {
            if rule.providers.is_empty() {
                global.insert(index);
            } else {
                for provider in &rule.providers {
                    scoped.entry(provider.clone()).or_default().insert(index);
                }
            }
        }
        let rules: Arc<[CompiledRule]> = rules
            .iter()
            .map(PromptRewriteRule::compile)
            .collect::<Result<_, _>>()?;
        let global = Arc::new(global);
        let selection = |scoped| {
            Arc::new(ProviderPromptRules {
                rules: Arc::clone(&rules),
                global: Arc::clone(&global),
                scoped,
            })
        };
        Ok(Self {
            all: (!global.is_empty()).then(|| selection(BTreeSet::new())),
            by_provider: scoped
                .into_iter()
                .map(|(id, indices)| (id, selection(indices)))
                .collect(),
        })
    }

    pub fn for_provider(&self, provider: &ProviderKind) -> Option<Arc<ProviderPromptRules>> {
        self.by_provider
            .get(provider)
            .or(self.all.as_ref())
            .cloned()
    }
}
