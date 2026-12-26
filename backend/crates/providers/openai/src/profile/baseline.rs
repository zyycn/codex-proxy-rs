//! OpenAI 客户端的离线版本、制品身份与预设环境默认值
//!
//! 更新时一并核验配套版本、构建号、时间及各架构制品身份
//! 各平台分别核验，版本相同不表示可以借用另一平台的资料

use chrono::{DateTime, Utc};

pub(super) const DESKTOP_ORIGINATOR: &str = "Codex Desktop";
pub(super) const CLI_ORIGINATOR: &str = "codex_cli_rs";
pub(super) const TUI_ORIGINATOR: &str = "codex-tui";
pub(super) const EXEC_ORIGINATOR: &str = "codex_exec";
pub(super) const TERMINAL: &str = "unknown";
pub(super) const MACOS_CLI_TERMINAL: &str = "Apple_Terminal/488.9";

pub(super) struct Environment {
    pub os_type: &'static str,
    pub os_version: &'static str,
    pub arch: &'static str,
}

pub(super) const MACOS_ENVIRONMENT: Environment = Environment {
    os_type: "Mac OS",
    os_version: "27.2.1",
    arch: "arm64",
};
pub(super) const LINUX_ENVIRONMENT: Environment = Environment {
    os_type: "Linux",
    os_version: "6.8.0",
    arch: "x86_64",
};
pub(super) const WINDOWS_ENVIRONMENT: Environment = Environment {
    os_type: "Windows",
    os_version: "10.0.26100",
    arch: "x86_64",
};

pub(super) struct CoreRelease {
    pub version: &'static str,
    pub verified_at_millis: i64,
}

impl CoreRelease {
    pub fn verified_at(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + chrono::Duration::milliseconds(self.verified_at_millis)
    }
}

pub(super) struct DesktopRelease {
    pub core: CoreRelease,
    pub version: &'static str,
    pub build: &'static str,
    pub chromium_major: u16,
}

pub(super) struct DesktopArtifact {
    pub arch: &'static str,
    pub size: u64,
    pub etag: &'static str,
}

// 官方 npm 稳定版本及六个平台依赖，核验于 2026-12-26T20:08:37Z
pub(super) const CLI_RELEASE: CoreRelease = CoreRelease {
    version: "0.180.0",
    verified_at_millis: 1_798_315_717_000,
};

// macOS arm64 ZIP；核验于 2026-12-26T20:08:37Z
pub(super) const MACOS_RELEASE: DesktopRelease = DesktopRelease {
    core: CoreRelease {
        version: "0.180.0-alpha.5.1",
        verified_at_millis: 1_798_315_717_000,
    },
    version: "26.1218.51550",
    build: "48034",
    chromium_major: 159,
};

// Windows 两种架构的 MSIX；核验于 2026-12-26T20:08:37Z
pub(super) const WINDOWS_RELEASE: DesktopRelease = DesktopRelease {
    core: CoreRelease {
        version: "0.180.0-alpha.5.1",
        verified_at_millis: 1_798_315_717_000,
    },
    version: "26.1218.51550",
    build: "48034",
    chromium_major: 159,
};
pub(super) const WINDOWS_ARTIFACTS: [DesktopArtifact; 2] = [
    DesktopArtifact {
        arch: "x86_64",
        size: 855_231_348,
        etag: "\"0x8DF614B1C6697CB\"",
    },
    DesktopArtifact {
        arch: "arm64",
        size: 877_867_266,
        etag: "\"0x8DF614B2281E180\"",
    },
];

// Linux 两种架构的 DEB；核验于 2026-12-26T20:08:37Z
pub(super) const LINUX_RELEASE: DesktopRelease = DesktopRelease {
    core: CoreRelease {
        version: "0.180.0-alpha.5.1",
        verified_at_millis: 1_798_315_717_000,
    },
    version: "26.1218.51550",
    build: "48034",
    chromium_major: 159,
};
pub(super) const LINUX_ARTIFACTS: [DesktopArtifact; 2] = [
    DesktopArtifact {
        arch: "x86_64",
        size: 540_885_846,
        etag: "\"0x8DF6099FF761201\"",
    },
    DesktopArtifact {
        arch: "arm64",
        size: 526_155_894,
        etag: "\"0x8DF6099FC5E5A88\"",
    },
];
