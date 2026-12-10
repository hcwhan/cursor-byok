//! Locates Pi and defines the managed installation and isolated profile paths.
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use crate::{Error, Result};

use super::{asset::PiAsset, types::PI_VERSION};

pub(crate) fn agent_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("pi-agent")
}

pub(crate) fn sandbox_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("pi-sandbox")
}

pub(crate) fn install_root(data_dir: &Path, target: &str) -> PathBuf {
    data_dir
        .join("bin")
        .join("pi")
        .join(PI_VERSION)
        .join(target)
}

pub(crate) fn managed_binary_path(data_dir: &Path) -> Option<PathBuf> {
    let asset = PiAsset::current_platform()?;
    let root = install_root(data_dir, asset.target);
    let binary = root.join(asset.executable_name());
    (binary.is_file() && root.join(".ready").is_file()).then_some(binary)
}

pub(crate) fn find_binary(data_dir: &Path, configured: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = configured.map(str::trim).filter(|path| !path.is_empty()) {
        return existing_path(Path::new(path));
    }
    if let Some(path) = managed_binary_path(data_dir) {
        return std::path::absolute(path).ok();
    }
    let executable = if cfg!(windows) { "pi.exe" } else { "pi" };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            if let Some(path) = existing_path(&dir.join(executable)) {
                return Some(path);
            }
        }
    }
    let mut roots = Vec::new();
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join(".local/bin"));
        roots.push(home.join(".pi/agent/install/current/bin"));
    }
    #[cfg(target_os = "macos")]
    roots.extend([
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ]);
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        roots.push(local.join("Programs/pi"));
        roots.push(local.join("pi/bin"));
    }
    roots
        .into_iter()
        .find_map(|root| existing_path(&root.join(executable)))
}

pub(crate) fn resolve_binary(data_dir: &Path, configured: Option<&str>) -> Result<PathBuf> {
    find_binary(data_dir, configured).ok_or_else(|| {
        match configured.map(str::trim).filter(|path| !path.is_empty()) {
            Some(path) => Error::Config(format!("Pi executable {path} does not exist or is not a file")),
            None => Error::Config("cannot find Pi: install the managed Pi runtime or set its executable path in the channel settings".into()),
        }
    })
}

fn existing_path(path: &Path) -> Option<PathBuf> {
    path.is_file()
        .then(|| std::path::absolute(path).ok())
        .flatten()
}

#[cfg(windows)]
pub(super) fn detach_console(command: &mut tokio::process::Command) {
    command.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
pub(super) fn detach_console(_command: &mut tokio::process::Command) {}

/// Reads the installed Pi CLI version by invoking `<binary> --version`.
pub(crate) async fn detect_version(binary: &Path) -> Option<String> {
    let mut command = tokio::process::Command::new(binary);
    detach_console(&mut command);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .ok()?
        .ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    extract_semver(&combined)
}

pub(crate) fn extract_semver(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .map(|token| token.trim_start_matches('v'))
        .find(|token| parse_semver(token).is_some())
        .map(str::to_owned)
}

pub(crate) fn version_lt(found: &str, required: &str) -> bool {
    match (parse_semver(found), parse_semver(required)) {
        (Some(a), Some(b)) => a < b,
        _ => false,
    }
}

fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let core = version.split('-').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_managed_install_is_discovered_and_an_explicit_path_wins() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path();
        let asset = PiAsset::current_platform().unwrap();
        let root = install_root(data, asset.target);
        let binary = root.join(asset.executable_name());
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&binary, "").unwrap();
        assert!(managed_binary_path(data).is_none());
        std::fs::write(root.join(".ready"), "").unwrap();
        assert_eq!(find_binary(data, None), Some(binary));
        let custom = data.join("custom-pi");
        std::fs::write(&custom, "").unwrap();
        assert_eq!(find_binary(data, custom.to_str()), Some(custom));
        let missing = data.join("missing-pi");
        let error = resolve_binary(data, missing.to_str()).unwrap_err();
        assert!(error.to_string().contains("missing-pi"));
    }

    #[test]
    fn parses_and_compares_pi_semver_versions() {
        assert_eq!(extract_semver("1.5.1\n").as_deref(), Some("1.5.1"));
        assert_eq!(extract_semver("pi v1.9.0\n").as_deref(), Some("1.9.0"));
        assert!(version_lt("1.5.1", "1.9.0"));
        assert!(version_lt("1.8.9", "1.9.0"));
        assert!(!version_lt("1.9.0", "1.9.0"));
        assert!(!version_lt("1.10.0", "1.9.0"));
    }
}
