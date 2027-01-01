//! 迁移随网关嵌入，修复脚本可为空且必须登记在同一份冻结清单中

use std::{collections::BTreeSet, fs, path::Path};

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=../../migrations");
    println!("cargo:rustc-check-cfg=cfg(cpr_migration_repairs)");
    let root = Path::new("../../migrations");
    let frozen = fs::read_to_string(root.join(".frozen-sha256"))?;
    let mut registered: BTreeSet<_> = frozen
        .lines()
        .filter_map(|line| line.split_once("  repairs/").map(|(_, file)| file))
        .collect();
    let mut targets = BTreeSet::new();
    let repairs = root.join("repairs");
    if repairs.try_exists()? {
        for file in fs::read_dir(repairs)? {
            let file = file?;
            let name = file.file_name();
            let name = name.to_str().expect("invalid repair filename");
            let Some(stem) = name.strip_suffix(".sql") else {
                continue;
            };
            let (version, description) = stem.split_once('_').expect("missing repair version");
            assert!(
                file.file_type()?.is_file()
                    && registered.remove(name)
                    && version.len() == 4
                    && version.bytes().all(|b| b.is_ascii_digit())
                    && !description.is_empty()
                    && description
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    && targets.insert(version.to_owned())
                    && frozen.lines().any(|line| line
                        .split_once("  ")
                        .is_some_and(|(_, path)| path.starts_with(&format!("{version}_")))),
                "invalid, duplicate or unregistered repair: {name}"
            );
        }
    }
    assert!(
        registered.is_empty(),
        "missing frozen repairs: {registered:?}"
    );
    if !targets.is_empty() {
        println!("cargo:rustc-cfg=cpr_migration_repairs");
    }
    Ok(())
}
