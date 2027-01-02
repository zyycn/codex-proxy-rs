//! 复用管理端错误目录的排序、类型映射和前端契约校验

use std::{collections::BTreeMap, fmt::Write as _, fs, path::PathBuf};

use gateway_admin::model::{
    AdminErrorKind,
    problem::{ProblemSpec, catalog},
};

pub(super) fn entries() -> impl Iterator<Item = &'static ProblemSpec> {
    let mut entries = BTreeMap::new();
    for spec in catalog() {
        assert!(
            entries.insert(spec.type_uri, spec).is_none(),
            "重复的错误类型 {}",
            spec.type_uri
        );
    }
    entries.into_values()
}

pub(super) fn target() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../frontend/src/api/types/problemCatalog.ts")
}

pub(super) fn check() {
    let actual = fs::read_to_string(target()).expect("读取前端错误类型清单");
    assert!(
        actual == typescript(),
        "请在仓库根目录运行 pnpm --dir frontend problems:generate 同步错误类型"
    );
}

pub(super) fn parameter_type(name: &str) -> &'static str {
    match name {
        "String" => "string",
        "usize" | "u64" => "number",
        _ => panic!("未声明的公开参数类型 {name}"),
    }
}

pub(super) fn typescript() -> String {
    let mut output = String::from(
        "// 由 gateway-admin 的 admin_problems 生成，请勿手动编辑\nexport const problems = {\n",
    );
    for spec in entries() {
        write!(output, "  '{}': [", spec.type_uri).unwrap();
        let multiline = !spec.parameters.is_empty();
        let separator = if multiline { ",\n    " } else { ", " };
        if multiline {
            output.push_str("\n    ");
        }
        write!(output, "{}", spec.status).unwrap();
        let unknown = spec.kind == AdminErrorKind::UpstreamResultUnknown;
        if !spec.parameters.is_empty() {
            let fields = spec
                .parameters
                .iter()
                .map(|(name, ty)| format!("{name}: '{}'", parameter_type(ty)))
                .collect::<Vec<_>>()
                .join(", ");
            write!(output, "{separator}{{ {fields} }}").unwrap();
        } else if unknown {
            output.push_str(", {}");
        }
        if unknown {
            write!(output, "{separator}'unknown'").unwrap();
        }
        if multiline {
            output.push_str(",\n  ");
        }
        output.push_str("],\n");
    }
    output.push_str("} as const\n");
    output
}
