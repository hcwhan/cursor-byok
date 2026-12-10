//! Maps supported platforms to pinned Pi release archives.
use super::types::PI_VERSION;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PiArchiveKind {
    TarGz,
    Zip,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PiAsset {
    pub target: &'static str,
    pub filename: &'static str,
    pub sha256: &'static str,
    pub archive: PiArchiveKind,
}

impl PiAsset {
    pub(crate) fn current_platform() -> Option<Self> {
        Self::for_platform(std::env::consts::OS, std::env::consts::ARCH)
    }

    pub(crate) fn for_platform(os: &str, arch: &str) -> Option<Self> {
        use PiArchiveKind::{TarGz, Zip};

        let (target, filename, sha256, archive) = match (os, arch) {
            ("macos", "aarch64") => (
                "darwin-arm64",
                "pi-darwin-arm64.tar.gz",
                "44f7e12c56ab2e444014dfc1ac5356be074f035d581da2b308514216aa2d38b9",
                TarGz,
            ),
            ("macos", "x86_64") => (
                "darwin-x64",
                "pi-darwin-x64.tar.gz",
                "e19cb8c6e05d7278af059d715027355962b886bea9d56b5f828a77d8df7a04b5",
                TarGz,
            ),
            ("linux", "aarch64") => (
                "linux-arm64",
                "pi-linux-arm64.tar.gz",
                "e3608e828dacdfaf0e02f5fece102ce71a11659027f2c8c902818684de1e27ad",
                TarGz,
            ),
            ("linux", "x86_64") => (
                "linux-x64",
                "pi-linux-x64.tar.gz",
                "fd0226bf0c1d11de33d7915d61fabc06f06c0549e9a5f2d4d936636a0293e842",
                TarGz,
            ),
            ("windows", "aarch64") => (
                "windows-arm64",
                "pi-windows-arm64.zip",
                "39c51be9ae742426c2d454192d16bb6cb7d89c1fe82367e80ffd33fc57f1209c",
                Zip,
            ),
            ("windows", "x86_64") => (
                "windows-x64",
                "pi-windows-x64.zip",
                "932913987c410707e6c9f6aed63492d5ef12415ff1a07507f4d8bb913d500d2e",
                Zip,
            ),
            _ => return None,
        };
        Some(Self {
            target,
            filename,
            sha256,
            archive,
        })
    }

    pub(crate) fn download_url(&self) -> String {
        format!(
            "https://github.com/earendil-works/pi/releases/download/v{PI_VERSION}/{}",
            self.filename
        )
    }

    pub(crate) fn executable_name(&self) -> &'static str {
        match self.archive {
            PiArchiveKind::TarGz => "pi",
            PiArchiveKind::Zip => "pi.exe",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_six_official_archives_and_no_other_platform() {
        let cases = [
            ("macos", "aarch64", "darwin-arm64", "tar.gz", "pi"),
            ("macos", "x86_64", "darwin-x64", "tar.gz", "pi"),
            ("linux", "aarch64", "linux-arm64", "tar.gz", "pi"),
            ("linux", "x86_64", "linux-x64", "tar.gz", "pi"),
            ("windows", "aarch64", "windows-arm64", "zip", "pi.exe"),
            ("windows", "x86_64", "windows-x64", "zip", "pi.exe"),
        ];
        for (os, arch, target, ext, executable) in cases {
            let asset = PiAsset::for_platform(os, arch).unwrap();
            assert_eq!(asset.target, target);
            assert_eq!(asset.executable_name(), executable);
            assert_eq!(asset.filename, format!("pi-{target}.{ext}"));
            assert_eq!(hex::decode(asset.sha256).unwrap().len(), 32);
            assert_eq!(
                asset.download_url(),
                format!("https://github.com/earendil-works/pi/releases/download/v1.9.0/pi-{target}.{ext}"),
            );
        }
        assert!(PiAsset::for_platform("linux", "x86").is_none());
        assert!(PiAsset::for_platform("freebsd", "x86_64").is_none());
    }
}
