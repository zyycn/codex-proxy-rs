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
}

pub(super) struct DesktopArtifact {
    pub arch: &'static str,
    pub size: u64,
    pub etag: &'static str,
}

// 官方 npm 稳定版本及六个平台依赖，核验于 2026-12-13T11:33:38Z
pub(super) const CLI_RELEASE: CoreRelease = CoreRelease {
    version: "0.177.4",
    verified_at_millis: 1_797_161_618_000,
};

// macOS arm64 ZIP 中的 Codex Framework 159.0.8154.59，与下方发布配套
pub(super) const MACOS_CHROMIUM_MAJOR: u16 = 159;
// macOS arm64 ZIP；核验于 2026-12-13T11:34:03Z
pub(super) const MACOS_RELEASE: DesktopRelease = DesktopRelease {
    core: CoreRelease {
        version: "0.177.4",
        verified_at_millis: 1_797_161_643_000,
    },
    version: "26.1209.41427",
    build: "40556",
};

// Windows 两种架构的 MSIX；核验于 2026-12-13T11:33:55Z
pub(super) const WINDOWS_RELEASE: DesktopRelease = DesktopRelease {
    core: CoreRelease {
        version: "0.177.4",
        verified_at_millis: 1_797_161_635_000,
    },
    version: "26.1209.41427",
    build: "40556",
};
pub(super) const WINDOWS_ARTIFACTS: [DesktopArtifact; 2] = [
    DesktopArtifact {
        arch: "x86_64",
        size: 773_705_386,
        etag: "\"0x8DF58E69BEB3536\"",
    },
    DesktopArtifact {
        arch: "arm64",
        size: 797_207_886,
        etag: "\"0x8DF58E6A0B9BF72\"",
    },
];

// Linux 两种架构的 DEB；核验于 2026-12-13T11:34:00Z
pub(super) const LINUX_RELEASE: DesktopRelease = DesktopRelease {
    core: CoreRelease {
        version: "0.177.4",
        verified_at_millis: 1_797_161_640_000,
    },
    version: "26.1209.41427",
    build: "40556",
};
pub(super) const LINUX_ARTIFACTS: [DesktopArtifact; 2] = [
    DesktopArtifact {
        arch: "x86_64",
        size: 532_449_018,
        etag: "\"0x8DF58B03EEDE248\"",
    },
    DesktopArtifact {
        arch: "arm64",
        size: 515_044_130,
        etag: "\"0x8DF58B03C18E8C6\"",
    },
];
