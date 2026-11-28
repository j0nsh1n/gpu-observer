//! Minimal async-signal-safe SIGINT / SIGTERM handling via `libc`.

use std::io;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Termination signal caught by the installed handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    SigInt,
    SigTerm,
}

extern "C" fn handle_stop_signal(sig: libc::c_int) {
    // Only record the first stop signal; atomic CAS is lock-free on Linux targets.
    let _ = STOP_SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
}

/// Installs `SIGINT` and `SIGTERM` handlers without `SA_RESTART` so blocking
/// waits wake immediately on delivery.
pub fn install_handlers() -> io::Result<()> {
    STOP_SIGNAL.store(0, Ordering::SeqCst);
    for sig in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: zeroed sigaction with a valid async-signal-safe handler and empty mask.
        let rc = unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_stop_signal as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = 0;
            libc::sigaction(sig, &sa, std::ptr::null_mut())
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Returns the first stop signal received so far, if any.
pub fn pending_signal() -> Option<SignalKind> {
    match STOP_SIGNAL.load(Ordering::SeqCst) {
        s if s == libc::SIGINT => Some(SignalKind::SigInt),
        s if s == libc::SIGTERM => Some(SignalKind::SigTerm),
        _ => None,
    }
}

/// Sleeps up to `duration`, returning early if interrupted by a signal (`EINTR`).
pub fn interruptible_sleep(duration: Duration) {
    let millis = duration.as_millis();
    if millis == 0 {
        return;
    }
    let timeout_ms = millis.min(i32::MAX as u128) as libc::c_int;
    // SAFETY: `nfds == 0` never dereferences the null `fds` pointer; `poll` simply sleeps until timeout or EINTR.
    let _ = unsafe { libc::poll(std::ptr::null_mut(), 0, timeout_ms) };
}
