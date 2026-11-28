//! Exclusive presence lock shared with `gpu-observer` and the home-server dashboard.
//!
//! While the recorder runs it holds a non-blocking exclusive `flock` on
//! `$XDG_RUNTIME_DIR/gpu-observer.lock`, matching `crates/app/src/presence.rs`,
//! so only one observer or recorder samples the GPU at a time and the dashboard pauses.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// File name shared with the desktop app and dashboard; changing it breaks coordination.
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

/// Takes the lock without waiting. `Ok(None)` means the app or another recorder already holds it.
pub fn acquire(path: &Path) -> io::Result<Option<PresenceLock>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)?;
    // SAFETY: the descriptor is owned by `file` and stays open for the duration of the call.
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
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch_lock(label: &str) -> (PathBuf, PathBuf) {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("home-server-dashboard-scratch")
            .join("gpu-observer")
            .join("recorder")
            .join(format!("test-presence-{label}-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join(LOCK_FILE_NAME);
        (dir, lock)
    }

    #[test]
    fn second_holder_is_refused_until_the_first_drops() {
        let (dir, path) = scratch_lock("exclusive");
        let first = acquire(&path).unwrap();
        assert!(first.is_some());
        // flock locks belong to the open file description, so a second open conflicts even in one process.
        assert!(acquire(&path).unwrap().is_none());
        drop(first);
        assert!(acquire(&path).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
