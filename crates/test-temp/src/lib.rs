//! Allocates self-cleaning per-test directories under the shared cursor-byok test root.

use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    time::Duration,
};

const TEMP_ROOT: &str = "cursor-byok";
const TEST_COMPONENT: &str = "test";
const PREFIX_ROOT: &str = ".tmp-";
const OWNER_SUFFIX: &str = ".lock";
const ALLOCATION_LOCK: &str = ".create.lock";

/// A test-owned directory under `<system temp>/cursor-byok/test/.tmp-<tag>-<random>`.
///
/// The owning test holds a file lock beside the directory. Dropping the guard
/// releases the lock and removes the directory when possible; failed cleanup
/// retries in the background, and the next allocation sweeps stale leftovers.
pub struct TestTempDir {
    path: PathBuf,
    lock_path: PathBuf,
    owner: Option<File>,
}

impl TestTempDir {
    pub fn new(tag: &str) -> Self {
        assert!(
            valid_tag(tag),
            "test temp directory tag must be non-empty ASCII letters, digits, or hyphens: {tag}"
        );
        let root = std::env::temp_dir().join(TEMP_ROOT).join(TEST_COMPONENT);
        fs::create_dir_all(&root).expect("create cursor-byok test temp directory");
        // Sweeping and creation share one lock, so a new directory cannot be
        // swept between its creation and acquiring its owner lock.
        let allocation_lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join(ALLOCATION_LOCK))
            .expect("open test temp allocation lock");
        allocation_lock
            .lock()
            .expect("acquire test temp allocation lock");
        sweep_released(&root);

        let prefix = format!("{PREFIX_ROOT}{tag}-");
        let directory = tempfile::Builder::new()
            .prefix(&prefix)
            .tempdir_in(&root)
            .expect("create test temp directory");
        let name = directory
            .path()
            .file_name()
            .expect("test temp directory name")
            .to_string_lossy();
        let lock_path = root.join(format!("{name}{OWNER_SUFFIX}"));
        let owner = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("create test temp owner lock");
        owner.lock().expect("lock test temp directory");
        let path = directory.keep();
        drop(allocation_lock);
        Self {
            path,
            lock_path,
            owner: Some(owner),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn close(mut self) -> std::io::Result<()> {
        drop(self.owner.take());
        let result = fs::remove_dir_all(&self.path);
        if result.is_ok() {
            let _ = fs::remove_file(&self.lock_path);
        }
        result
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        drop(self.owner.take());
        if fs::remove_dir_all(&self.path).is_ok() {
            let _ = fs::remove_file(&self.lock_path);
            return;
        }
        if self.path.exists() {
            // Handles such as SQLite connections close asynchronously, so retry
            // after the owning test has released its remaining locals.
            let path = self.path.clone();
            let lock_path = self.lock_path.clone();
            std::thread::spawn(move || {
                for _ in 0..100 {
                    std::thread::sleep(Duration::from_millis(20));
                    if fs::remove_dir_all(&path).is_ok() {
                        let _ = fs::remove_file(&lock_path);
                        return;
                    }
                    if !path.exists() {
                        return;
                    }
                }
            });
        }
    }
}

fn valid_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn sweep_released(root: &Path) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(directory_name) = name.strip_suffix(OWNER_SUFFIX) {
            if directory_name.starts_with(PREFIX_ROOT) && !root.join(directory_name).exists() {
                let _ = fs::remove_file(entry.path());
            }
            continue;
        }
        if !name.starts_with(PREFIX_ROOT) || !entry.path().is_dir() {
            continue;
        }
        let lock_path = root.join(format!("{name}{OWNER_SUFFIX}"));
        let Ok(marker) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
            continue;
        };
        if marker.try_lock().is_ok() {
            let removed = fs::remove_dir_all(entry.path()).is_ok();
            drop(marker);
            if removed {
                let _ = fs::remove_file(&lock_path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        std::env::temp_dir().join(TEMP_ROOT).join(TEST_COMPONENT)
    }

    #[test]
    fn allocates_under_the_shared_root_with_the_tagged_prefix() {
        let directory = TestTempDir::new("sample");
        assert_eq!(directory.path().parent(), Some(root().as_path()));
        assert!(directory
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".tmp-sample-"));
    }

    #[test]
    #[should_panic(expected = "test temp directory tag")]
    fn rejects_a_tag_that_could_escape_the_temp_root() {
        let _ = TestTempDir::new("../escape");
    }

    #[test]
    fn an_active_directory_survives_the_next_allocation() {
        let active = TestTempDir::new("active");
        let next = TestTempDir::new("next");
        assert!(active.path().exists());
        assert!(next.path().exists());
    }

    #[test]
    fn a_released_leftover_is_removed_by_the_next_allocation() {
        let root = root();
        fs::create_dir_all(&root).unwrap();
        let stale = root.join(format!("{PREFIX_ROOT}stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&stale);
        fs::create_dir(&stale).unwrap();
        let lock_path = root.join(format!(
            "{}{OWNER_SUFFIX}",
            stale.file_name().unwrap().to_string_lossy()
        ));
        File::create(&lock_path).unwrap();
        let next = TestTempDir::new("sweep");
        assert!(!stale.exists());
        assert!(!lock_path.exists());
        drop(next);
    }

    #[cfg(windows)]
    #[test]
    fn a_directory_whose_database_was_still_open_is_removed_once_released() {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = TestTempDir::new("locked");
        let path = directory.path().to_path_buf();
        let open = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(path.join("test.db"))
            .unwrap();
        drop(directory);
        assert!(path.exists());
        drop(open);
        let next = TestTempDir::new("sweep");
        assert!(!path.exists());
        drop(next);
    }

    #[test]
    fn dropping_without_open_handles_removes_the_directory() {
        let directory = TestTempDir::new("drop");
        let path = directory.path().to_path_buf();
        drop(directory);
        assert!(!path.exists());
    }
}
