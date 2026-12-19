//! Private run-directory ownership and atomic daemon discovery.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use board_protocol::DaemonInfo;

/// Startup failure while acquiring the daemon's data root.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// A daemon already holds this home's lock.
    #[error("already running")]
    AlreadyRunning,
    /// A filesystem operation failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Discovery metadata could not be encoded.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Exclusive ownership of one daemon home. Call its filesystem methods on a
/// blocking thread; dropping it removes discovery before releasing the lock.
pub struct RunDir {
    home: PathBuf,
    lock: File,
}

impl std::fmt::Debug for RunDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunDir")
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

impl RunDir {
    /// Takes the single-instance lock before changing any per-start files.
    pub fn acquire(home: &Path) -> Result<Self, RunError> {
        private_dir(home)?;
        let home = fs::canonicalize(home)?;
        let run = home.join("run");
        private_dir(&run)?;
        let mut lock = private_file(&run.join("boardd.lock"), false)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(RunError::AlreadyRunning),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        lock.set_len(0)?;
        writeln!(lock, "{}", std::process::id())?;
        let owner = Self { home, lock };
        // A stale discovery file must never advertise this startup as ready.
        remove_if_present(&owner.home.join("run/daemon.json"))?;
        private_dir(&owner.home.join("logs"))?;
        remove_if_present(&owner.home.join("run/token"))?;
        Ok(owner)
    }

    /// Canonical data root.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Unix socket rendezvous path.
    pub fn socket(&self) -> PathBuf {
        self.home.join("run/boardd.sock")
    }

    /// Writes discovery to a temp file and syncs it, ready to rename.
    pub fn stage_publish(&self, info: &DaemonInfo) -> Result<Staged, RunError> {
        let staged = Staged {
            path: self.home.join("run/daemon.json.tmp"),
            committed: false,
        };
        let mut file = private_file(&staged.path, true)?;
        serde_json::to_writer(&mut file, info)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(staged)
    }

    /// Renames the staged file to `daemon.json`.
    pub fn commit_publish(&self, mut staged: Staged) -> Result<(), RunError> {
        fs::rename(&staged.path, self.home.join("run/daemon.json"))?;
        staged.committed = true;
        Ok(())
    }
}

/// A staged discovery file bound to [`RunDir`]. Dropping it without
/// [`RunDir::commit_publish`] removes the temporary file.
#[derive(Debug)]
pub struct Staged {
    path: PathBuf,
    committed: bool,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.committed {
            let _ = remove_if_present(&self.path);
        }
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        for path in [self.home.join("run/daemon.json"), self.socket()] {
            if let Err(error) = remove_if_present(&path) {
                tracing::warn!(%error, path = %path.display(), "daemon.cleanup.failed");
            }
        }
        // Clear the pid while the lock is still held, so a later reuse of
        // this pid never reads as a starting daemon.
        if let Err(error) = self.lock.set_len(0) {
            tracing::warn!(%error, "daemon.cleanup.failed");
        }
        if let Err(error) = self.lock.unlock() {
            tracing::warn!(%error, "daemon.unlock.failed");
        }
    }
}

fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn private_file(path: &Path, truncate: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(truncate)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_permissions_and_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("run")).unwrap();
        let lock_path = temp.path().join("run/boardd.lock");
        fs::write(&lock_path, "999999999999999999999999999999\n").unwrap();
        let run = RunDir::acquire(temp.path()).unwrap();
        let pid_line = format!("{}\n", std::process::id());
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), pid_line);
        assert!(matches!(
            RunDir::acquire(temp.path()),
            Err(RunError::AlreadyRunning)
        ));
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), pid_line);
        assert!(!temp.path().join("run/token").exists());
        for (path, mode) in [
            (temp.path().to_path_buf(), 0o700),
            (temp.path().join("run"), 0o700),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
        drop(run);
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), "");
        let _next = RunDir::acquire(temp.path()).unwrap();
        assert!(!temp.path().join("run/token").exists());
    }
}
