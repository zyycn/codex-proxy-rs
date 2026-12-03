//! Windows 安装器内的版本、架构与 CL 必须来自同一应用包

use crate::profile::{
    installer,
    selection::{Architecture, ClientKind, Platform, ReleaseTarget},
};
use std::io::Cursor;

fn target() -> ReleaseTarget {
    ReleaseTarget {
        client: ClientKind::Desktop,
        platform: Platform::Windows,
        arch: Architecture::Amd64,
    }
}

fn package(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut archive = sevenz_rust2::ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    for (name, body) in files {
        archive
            .push_archive_entry(
                sevenz_rust2::ArchiveEntry::new_file(name),
                Some(body.as_slice()),
            )
            .unwrap();
    }
    let mut installer = b"MZ fixture installer prefix".to_vec();
    installer.extend(archive.finish().unwrap().into_inner());
    installer.extend_from_slice(b"installer trailer");
    installer
}

#[test]
fn embedded_archive_requires_matching_version_architecture_and_unique_runtime() {
    let files = vec![
        ("resources/app.asar", super::artifact::asar("8.2.1")),
        (
            "resources/bin/language_server.exe",
            super::artifact::executable(target(), "internal-version"),
        ),
    ];
    let bytes = package(&files);
    assert_eq!(
        installer::verify(Cursor::new(&bytes), target(), "8.2.1").unwrap(),
        1_234_567_890
    );
    assert!(installer::verify(Cursor::new(&bytes), target(), "8.2.2").is_err());
    let arm = ReleaseTarget {
        arch: Architecture::Arm64,
        ..target()
    };
    assert!(installer::verify(Cursor::new(&bytes), arm, "8.2.1").is_err());
    for files in [
        vec![files[0].clone()],
        vec![files[1].clone()],
        vec![files[0].clone(), files[1].clone(), files[1].clone()],
    ] {
        assert!(installer::verify(Cursor::new(package(&files)), target(), "8.2.1").is_err());
    }
    assert!(installer::verify(Cursor::new(&bytes[..40]), target(), "8.2.1").is_err());
}
