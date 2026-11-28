//! While the app runs it holds an exclusive `flock` on `$XDG_RUNTIME_DIR/gpu-observer.lock`.
//! The home-server dashboard checks this lock and stops reading the card while it is held,
//! so only one observer samples the GPU at a time (owner decision 2026-11-27).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// File name shared with the dashboard; changing it breaks the hand-off.
pub const LOCK_FILE_NAME: &str = "gpu-observer.lock";

/// Holding this value keeps the lock; the kernel releases it when the process exits.
#[derive(Debug)]
pub struct PresenceLock {
    _file: File,
}

/// `$XDG_RUNTIME_DIR/gpu-observer.lock`, or `None` when the session has no runtime dir.
pub fn default_lock_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let dir = PathBuf::from(dir);
    dir.is_absolute().then(|| dir.join(LOCK_FILE_NAME))
}

/// Takes the lock without waiting. `Ok(None)` means another observer app already holds it.
pub fn acquire(path: &Path) -> io::Result<Option<PresenceLock>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)?;
    // SAFETY: the descriptor is owned by `file` and stays open for the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(PresenceLock { _file: file }));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(None)
    } else {
        Err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_lock(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gpu-observer-presence-{name}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(LOCK_FILE_NAME)
    }

    #[test]
    fn second_holder_is_refused_until_the_first_drops() {
        let path = temp_lock("exclusive");
        let first = acquire(&path).unwrap();
        assert!(first.is_some());
        // flock locks belong to the open file description, so a second open conflicts even in one process.
        assert!(acquire(&path).unwrap().is_none());
        drop(first);
        assert!(acquire(&path).unwrap().is_some());
    }
}
