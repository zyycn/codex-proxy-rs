//! 插件开发命令统一的人读输出与机器可读结果

use std::path::Path;

use serde_json::{Value, json};

pub(crate) type Outcome = Result<Report, Failure>;

#[derive(Debug)]
pub(crate) struct Report {
    text: String,
    data: Value,
    artifacts: Value,
    not_checked: &'static [&'static str],
}

impl Report {
    pub(crate) fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            data: json!({}),
            artifacts: json!([]),
            not_checked: &[],
        }
    }

    pub(crate) fn data(mut self, data: Value) -> Self {
        self.data = data;
        self
    }

    pub(crate) fn artifacts(mut self, artifacts: Value) -> Self {
        self.artifacts = artifacts;
        self
    }

    pub(crate) fn not_checked(mut self, steps: &'static [&'static str]) -> Self {
        self.not_checked = steps;
        self
    }
}

#[derive(Debug)]
pub(crate) struct Failure {
    diagnostic: Box<Value>,
    data: Value,
}

impl Failure {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            diagnostic: Box::new(json!({"code":code, "message":message.into()})),
            data: json!({}),
        }
    }

    pub(crate) fn file(mut self, path: &Path) -> Self {
        self.diagnostic["file"] = json!(path.to_string_lossy());
        self
    }

    pub(crate) fn pointer(mut self, path: impl Into<String>) -> Self {
        self.diagnostic["pointer"] = json!(path.into());
        self
    }

    pub(crate) fn hint(mut self, hint: impl Into<String>) -> Self {
        self.diagnostic["hint"] = json!(hint.into());
        self
    }

    pub(crate) fn data(mut self, data: Value) -> Self {
        self.data = data;
        self
    }
}

pub(crate) fn emit(command: Option<&str>, outcome: Outcome, json: bool) {
    if !json {
        match outcome {
            Ok(report) => println!("{}", report.text),
            Err(failure) => {
                let diagnostic = &failure.diagnostic;
                eprintln!("{}", diagnostic["message"].as_str().unwrap_or_default());
                for key in ["file", "pointer", "hint"] {
                    if let Some(detail) = diagnostic[key].as_str() {
                        eprintln!("{detail}");
                    }
                }
            }
        }
        return;
    }

    let ok = outcome.is_ok();
    let (data, artifacts, diagnostics, not_checked) = match outcome {
        Ok(report) => (report.data, report.artifacts, json!([]), report.not_checked),
        Err(failure) => (
            failure.data,
            json!([]),
            json!([failure.diagnostic]),
            &[][..],
        ),
    };
    let not_checked = not_checked
        .iter()
        .copied()
        .chain(["host_compatibility", "runtime_registration"])
        .collect::<Vec<_>>();
    let result = json!({
        "schema_version": 1,
        "command": command,
        "ok": ok,
        "data": data,
        "artifacts": artifacts,
        "diagnostics": diagnostics,
        "not_checked": not_checked,
    });
    println!("{result}");
}
