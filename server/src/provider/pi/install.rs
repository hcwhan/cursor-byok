//! Downloads, verifies and publishes one managed Pi installation at a time.
use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use flate2::read::GzDecoder;
use futures_util::StreamExt;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::{network, store::Store, Error, Result};

use super::{
    asset::{PiArchiveKind, PiAsset},
    binary::{agent_dir, detach_console, install_root, managed_binary_path},
    types::{PiRuntimePhase as Phase, PiRuntimeState as State, PiRuntimeStatus, PI_VERSION},
};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const VALIDATION_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

pub(crate) struct PiInstaller {
    data_dir: PathBuf,
    state: Arc<Mutex<InstallState>>,
}

struct InstallState {
    status: PiRuntimeStatus,
    cancellation: Option<CancellationToken>,
}

impl PiInstaller {
    pub(crate) fn new(data_dir: PathBuf) -> Self {
        let status = idle_status(&data_dir);
        Self {
            data_dir,
            state: Arc::new(Mutex::new(InstallState {
                status,
                cancellation: None,
            })),
        }
    }

    pub(crate) fn status(&self) -> PiRuntimeStatus {
        let mut state = self.state.lock();
        if state.cancellation.is_none()
            && (state.status.state == State::Ready || managed_binary_path(&self.data_dir).is_some())
        {
            state.status = idle_status(&self.data_dir);
        }
        state.status.clone()
    }

    pub(crate) fn start(&self, store: Store) -> PiRuntimeStatus {
        let Some(asset) = PiAsset::current_platform() else {
            return self.status();
        };
        self.start_download(store, asset, asset.download_url())
    }

    fn start_download(&self, store: Store, asset: PiAsset, url: String) -> PiRuntimeStatus {
        let mut current = self.state.lock();
        if current.cancellation.is_some() {
            return current.status.clone();
        }
        let mut status = idle_status(&self.data_dir);
        if status.managed_installed {
            current.status = status.clone();
            return status;
        }
        status.state = State::Initializing;
        status.phase = Some(Phase::Checking);
        current.status = status.clone();
        let cancellation = CancellationToken::new();
        current.cancellation = Some(cancellation.clone());

        let state = Arc::clone(&self.state);
        let data_dir = self.data_dir.clone();
        tokio::spawn(async move {
            let result = install_archive(
                &store,
                &data_dir,
                asset,
                &url,
                &cancellation,
                |phase, bytes, total| {
                    let mut state = state.lock();
                    state.status.phase = Some(phase);
                    state.status.downloaded_bytes = bytes;
                    state.status.total_bytes = total;
                },
            )
            .await;
            let mut status = idle_status(&data_dir);
            match result {
                Ok(()) | Err(Error::Cancelled) => {}
                Err(error) => {
                    status.state = State::Failed;
                    status.error = Some(format!("Pi installation failed: {error}"));
                }
            }
            let mut current = state.lock();
            current.status = status;
            current.cancellation = None;
        });
        status
    }

    pub(crate) fn cancel(&self) -> PiRuntimeStatus {
        if let Some(token) = self.state.lock().cancellation.as_ref() {
            token.cancel();
        }
        self.status()
    }
}

fn idle_status(data_dir: &Path) -> PiRuntimeStatus {
    let binary = managed_binary_path(data_dir);
    let (state, error) = if PiAsset::current_platform().is_none() {
        (
            State::Unsupported,
            Some(format!(
                "unsupported Pi platform: {}/{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            )),
        )
    } else if binary.is_some() {
        (State::Ready, None)
    } else {
        (State::Uninitialized, None)
    };
    PiRuntimeStatus {
        state,
        phase: None,
        version: PI_VERSION.into(),
        installed_version: binary.as_ref().map(|_| PI_VERSION.into()),
        upgrade_available: false,
        binary_path: binary
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        managed_installed: binary.is_some(),
        downloaded_bytes: 0,
        total_bytes: None,
        error,
    }
}

async fn install_archive(
    store: &Store,
    data_dir: &Path,
    asset: PiAsset,
    url: &str,
    cancel: &CancellationToken,
    progress: impl Fn(Phase, u64, Option<u64>),
) -> Result<()> {
    check_cancelled(cancel)?;
    let root = install_root(data_dir, asset.target);
    let parent = root
        .parent()
        .expect("Pi install root has a version directory");
    tokio::fs::create_dir_all(parent).await?;
    // Keep staging on the same filesystem as the final atomic rename.
    let staging = tempfile::Builder::new()
        .prefix(".pi-staging-")
        .tempdir_in(parent)?;
    let archive_path = staging.path().join("download.part");
    let package = staging.path().join("package");

    let client = network::client(store).await?;
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(Error::Cancelled),
        response = client.get(url).timeout(DOWNLOAD_TIMEOUT).send() => response?,
    }
    .error_for_status()?;
    let total = response.content_length();
    if total.is_some_and(|size| size > MAX_ARCHIVE_BYTES) {
        return Err(archive_too_large());
    }
    progress(Phase::Downloading, 0, total);
    let mut archive = tokio::fs::File::create(&archive_path).await?;
    let mut stream = response.bytes_stream();
    let mut sha = Sha256::new();
    let mut bytes = 0;
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let chunk = chunk?;
        bytes += chunk.len() as u64;
        if bytes > MAX_ARCHIVE_BYTES {
            return Err(archive_too_large());
        }
        archive.write_all(&chunk).await?;
        sha.update(&chunk);
        progress(Phase::Downloading, bytes, total);
    }
    archive.flush().await?;
    drop(archive);
    check_cancelled(cancel)?;

    progress(Phase::Verifying, bytes, total);
    let actual = hex::encode(sha.finalize());
    if actual != asset.sha256 {
        return Err(Error::Config(format!(
            "Pi archive checksum mismatch: expected {}, received {actual}",
            asset.sha256
        )));
    }

    progress(Phase::Installing, bytes, total);
    let cancel_extraction = cancel.clone();
    let package = tokio::task::spawn_blocking(move || {
        extract_package(&archive_path, &package, asset, &cancel_extraction)
    })
    .await
    .map_err(|error| Error::Config(format!("Pi extraction task failed: {error}")))??;
    check_cancelled(cancel)?;

    progress(Phase::Validating, bytes, total);
    validate_runtime(data_dir, &package, asset, cancel).await?;
    check_cancelled(cancel)?;
    // Nothing becomes discoverable until the staged, validated package is published.
    let marker = package.join(".ready");
    tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(marker)
        .await?
        .write_all(format!("pi {PI_VERSION}\n").as_bytes())
        .await?;
    check_cancelled(cancel)?;
    if managed_binary_path(data_dir).is_none() {
        match tokio::fs::remove_dir_all(&root).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        tokio::fs::rename(&package, &root).await?;
    }
    Ok(())
}

fn extract_package(
    archive: &Path,
    destination: &Path,
    asset: PiAsset,
    cancel: &CancellationToken,
) -> Result<PathBuf> {
    let file = fs::File::open(archive)?;
    fs::create_dir(destination)?;
    match asset.archive {
        PiArchiveKind::TarGz => {
            let mut archive = tar::Archive::new(GzDecoder::new(file));
            for entry in archive.entries()? {
                check_cancelled(cancel)?;
                let mut entry = entry?;
                let kind = entry.header().entry_type();
                let path = entry.path()?.into_owned();
                let mode = entry.header().mode()?;
                extract_entry(
                    destination,
                    &path,
                    kind.is_dir(),
                    kind.is_file(),
                    mode,
                    &mut entry,
                )?;
            }
        }
        PiArchiveKind::Zip => {
            let mut archive = zip::ZipArchive::new(file).map_err(zip_error)?;
            for index in 0..archive.len() {
                check_cancelled(cancel)?;
                let mut entry = archive.by_index(index).map_err(zip_error)?;
                let path = PathBuf::from(entry.name());
                let mode = entry.unix_mode().unwrap_or(0);
                let file_type = mode & 0o170000;
                let directory = entry.is_dir() && matches!(file_type, 0 | 0o040000);
                let regular = entry.is_file() && matches!(file_type, 0 | 0o100000);
                extract_entry(destination, &path, directory, regular, mode, &mut entry)?;
            }
        }
    }
    // The published tarballs wrap the package in pi/; the Windows ZIP is flat.
    let root = if destination.join(asset.executable_name()).is_file() {
        destination.to_owned()
    } else {
        destination.join("pi")
    };
    let executable = root.join(asset.executable_name());
    if !executable.is_file() || !root.join("package.json").is_file() {
        return Err(Error::Config(
            "Pi archive is missing its executable or package.json".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(executable, fs::Permissions::from_mode(0o700))?;
    }
    Ok(root)
}

fn extract_entry(
    root: &Path,
    path: &Path,
    directory: bool,
    regular: bool,
    mode: u32,
    entry: &mut impl Read,
) -> Result<()> {
    if (!directory && !regular)
        || path.as_os_str().is_empty()
        || path.components().any(|component| match component {
            Component::CurDir => false,
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                name.contains(['\\', ':']) || (cfg!(windows) && name.ends_with(['.', ' ']))
            }
            _ => true,
        })
    {
        return Err(Error::Config(format!(
            "unsafe Pi archive entry: {}",
            path.display()
        )));
    }
    let output = root.join(path);
    if directory {
        fs::create_dir_all(output)?;
    } else {
        fs::create_dir_all(output.parent().expect("archive output stays under root"))?;
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if mode & 0o111 == 0 { 0o600 } else { 0o700 });
        }
        #[cfg(not(unix))]
        let _ = mode;
        io::copy(entry, &mut options.open(output)?)?;
    }
    Ok(())
}

async fn validate_runtime(
    data_dir: &Path,
    package: &Path,
    asset: PiAsset,
    cancel: &CancellationToken,
) -> Result<()> {
    let executable = std::path::absolute(package.join(asset.executable_name()))?;
    let mut command = tokio::process::Command::new(executable);
    detach_console(&mut command);
    command
        .arg("--version")
        .env("PI_CODING_AGENT_DIR", agent_dir(data_dir))
        .env("PI_PACKAGE_DIR", package)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::select! {
        _ = cancel.cancelled() => return Err(Error::Cancelled),
        output = tokio::time::timeout(VALIDATION_TIMEOUT, command.output()) => {
            output.map_err(|_| Error::Config("Pi version check timed out".into()))??
        }
    };
    if !output.status.success() {
        return Err(Error::Config(format!(
            "Pi version check failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let version = String::from_utf8_lossy(&output.stdout);
    if !version.split_whitespace().any(|word| word == PI_VERSION) {
        return Err(Error::Config(format!(
            "expected Pi {PI_VERSION}, got {}",
            version.trim()
        )));
    }
    Ok(())
}

fn archive_too_large() -> Error {
    Error::Config("Pi archive exceeds the 128 MiB limit".into())
}

fn zip_error(error: zip::result::ZipError) -> Error {
    Error::Config(format!("invalid Pi ZIP archive: {error}"))
}

fn check_cancelled(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const PACKAGE_JSON: &[u8] = br#"{"version":"1.9.0"}"#;
    const FAKE_PI: &[u8] =
        b"#!/bin/sh\ntest -f \"$PI_PACKAGE_DIR/package.json\" && printf '1.9.0\\n'\n";

    fn tar_package(executable: &[u8]) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (path, contents) in [
            ("pi/pi", executable),
            ("pi/package.json", PACKAGE_JSON),
            ("pi/assets/theme", b"asset".as_slice()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, path, contents).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn zip_package(entries: &[(&str, &[u8])], symlink: bool) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for &(path, contents) in entries {
            zip.start_file(path, options).unwrap();
            zip.write_all(contents).unwrap();
        }
        if symlink {
            zip.add_symlink("outside", "../escape", options).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn keeps_the_executable_and_all_sibling_resources_in_tar_and_zip() {
        let windows = PiAsset::for_platform("windows", "x86_64").unwrap();
        let linux = PiAsset::for_platform("linux", "x86_64").unwrap();
        let zip = zip_package(
            &[
                ("pi.exe", FAKE_PI),
                ("package.json", PACKAGE_JSON),
                ("assets/theme", b"asset"),
            ],
            false,
        );
        for (asset, bytes) in [(windows, zip), (linux, tar_package(FAKE_PI))] {
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join(asset.filename);
            fs::write(&file, bytes).unwrap();
            let root = extract_package(
                &file,
                &temp.path().join("stage"),
                asset,
                &CancellationToken::new(),
            )
            .unwrap();
            assert_eq!(
                fs::read(root.join(asset.executable_name())).unwrap(),
                FAKE_PI
            );
            assert_eq!(fs::read(root.join("package.json")).unwrap(), PACKAGE_JSON);
            assert_eq!(fs::read(root.join("assets/theme")).unwrap(), b"asset");
        }
    }

    #[test]
    fn rejects_traversal_and_links_instead_of_writing_outside_staging() {
        let temp = tempfile::tempdir().unwrap();
        let asset = PiAsset::for_platform("windows", "x86_64").unwrap();
        let archives = [
            zip_package(&[("../escape", b"no")], false),
            zip_package(&[("/escape", b"no")], false),
            zip_package(&[], true),
        ];
        for (index, bytes) in archives.into_iter().enumerate() {
            let path = temp.path().join(format!("archive-{index}.zip"));
            fs::write(&path, bytes).unwrap();
            let error = extract_package(
                &path,
                &temp.path().join(format!("stage-{index}")),
                asset,
                &CancellationToken::new(),
            )
            .unwrap_err();
            assert!(error.to_string().contains("unsafe Pi archive entry"));
        }

        // Write a raw tar header because the tar builder's safe path API rejects traversal.
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut header = tar::Header::new_gnu();
        header.as_mut_bytes()[..9].copy_from_slice(b"../escape");
        header.set_mode(0o644);
        header.set_size(2);
        header.set_cksum();
        tar.append(&header, b"no".as_slice()).unwrap();
        let file = temp.path().join("traversal.tar.gz");
        fs::write(&file, tar.into_inner().unwrap().finish().unwrap()).unwrap();
        let asset = PiAsset::for_platform("linux", "x86_64").unwrap();
        let error = extract_package(
            &file,
            &temp.path().join("tar-stage"),
            asset,
            &CancellationToken::new(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("unsafe Pi archive entry"));
        assert!(!temp.path().join("escape").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn downloads_once_validates_and_publishes_the_entire_package() {
        let (temp, store) = crate::store::testing::temp_store().await;
        let bytes = tar_package(FAKE_PI);
        let mut asset = PiAsset::current_platform().unwrap();
        asset.sha256 = Box::leak(hex::encode(Sha256::digest(&bytes)).into_boxed_str());
        let (url, server) = serve(axum::body::Body::from(bytes)).await;
        let installer = PiInstaller::new(temp.path().to_owned());
        assert_eq!(
            installer
                .start_download(store.clone(), asset, url.clone())
                .state,
            State::Initializing
        );
        assert_eq!(
            installer.start_download(store, asset, url).state,
            State::Initializing
        );
        let status = wait_until(&installer, |status| status.state != State::Initializing).await;
        assert_eq!(status.state, State::Ready, "{:?}", status.error);
        let binary = managed_binary_path(temp.path()).unwrap();
        let root = binary.parent().unwrap();
        assert_eq!(fs::read(root.join("assets/theme")).unwrap(), b"asset");
        assert_eq!(fs::read(root.join("package.json")).unwrap(), PACKAGE_JSON);
        assert_eq!(root.parent().unwrap().read_dir().unwrap().count(), 1);
        assert_eq!(
            PiInstaller::new(temp.path().to_owned()).status().state,
            State::Ready
        );
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_to_publish_a_verified_archive_with_the_wrong_cli_version() {
        let (temp, store) = crate::store::testing::temp_store().await;
        let bytes = tar_package(b"#!/bin/sh\necho 0.0.0\n");
        let mut asset = PiAsset::current_platform().unwrap();
        asset.sha256 = Box::leak(hex::encode(Sha256::digest(&bytes)).into_boxed_str());
        let (url, server) = serve(axum::body::Body::from(bytes)).await;
        let installer = PiInstaller::new(temp.path().to_owned());
        installer.start_download(store, asset, url);
        let status = wait_until(&installer, |status| status.state == State::Failed).await;
        assert!(status
            .error
            .unwrap()
            .contains("expected Pi 1.9.0, got 0.0.0"));
        assert!(managed_binary_path(temp.path()).is_none());
        let root = install_root(temp.path(), asset.target);
        assert_eq!(root.parent().unwrap().read_dir().unwrap().count(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn checksum_mismatch_and_cancelled_download_never_publish_or_leave_staging() {
        let (temp, store) = crate::store::testing::temp_store().await;
        let asset = PiAsset::current_platform().unwrap();
        let installer = PiInstaller::new(temp.path().to_owned());
        let (url, server) = serve(axum::body::Body::from("wrong digest")).await;
        installer.start_download(store.clone(), asset, url);
        let failed = wait_until(&installer, |status| status.state == State::Failed).await;
        assert!(failed.error.unwrap().contains("checksum mismatch"));
        let root = install_root(temp.path(), asset.target);
        assert_eq!(root.parent().unwrap().read_dir().unwrap().count(), 0);
        server.abort();

        let slow = futures_util::stream::once(async {
            Ok::<_, io::Error>(bytes::Bytes::from_static(b"start"))
        })
        .chain(futures_util::stream::pending());
        let (url, server) = serve(axum::body::Body::from_stream(slow)).await;
        installer.start_download(store, asset, url);
        wait_until(&installer, |status| status.downloaded_bytes > 0).await;
        installer.cancel();
        wait_until(&installer, |status| status.state == State::Uninitialized).await;
        assert_eq!(root.parent().unwrap().read_dir().unwrap().count(), 0);
        server.abort();
    }

    async fn wait_until(
        installer: &PiInstaller,
        ready: impl Fn(&PiRuntimeStatus) -> bool,
    ) -> PiRuntimeStatus {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let status = installer.status();
                if ready(&status) {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    async fn serve(body: axum::body::Body) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let body = Arc::new(Mutex::new(Some(body)));
        let router = axum::Router::new().route(
            "/",
            axum::routing::get(move || async move {
                body.lock().take().expect("only one archive request")
            }),
        );
        (
            url,
            tokio::spawn(async move {
                axum::serve(listener, router).await.unwrap();
            }),
        )
    }
}
