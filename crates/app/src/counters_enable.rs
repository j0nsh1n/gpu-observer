//! Fixed-argv `pkexec` launcher for the root-owned `gpu-counters` service.
//!
//! Spawns `pkexec /usr/local/libexec/gpu-counters serve --slot <slot> --window-ms 100 --ttl-min 15`
//! with no shell, stdin redirected from null, stdout/stderr redirected to a small log in the app's
//! state directory, and returns immediately with `starting`. A detached watcher thread reports the
//! outcome (`running`, `cancelled`, `denied`, `failed`) through `observer_live`; app shutdown never
//! waits for the child so the root service ends on its own 15-minute idle TTL.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::counters::CountersClient;

/// Absolute path: a PATH lookup could pick up a look-alike prompt planted earlier in the user's PATH.
pub const PKEXEC_BIN: &str = "/usr/bin/pkexec";
pub const COUNTERS_HELPER_PATH: &str = "/usr/local/libexec/gpu-counters";
pub const COUNTERS_WINDOW_MS_ARG: &str = "100";
pub const COUNTERS_TTL_MIN_ARG: &str = "15";
pub const ENABLE_SOCKET_TIMEOUT: Duration = Duration::from_secs(20);
pub const ENABLE_LOG_FILENAME: &str = "counters-enable.log";
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Validates a canonical PCI slot address (`DDDD:BB:DD.F`, hex digits).
pub fn is_valid_pci_slot(slot: &str) -> bool {
    let bytes = slot.as_bytes();
    if bytes.len() != 12 {
        return false;
    }
    let hex_positions = [0, 1, 2, 3, 5, 6, 8, 9, 11];
    bytes[4] == b':'
        && bytes[7] == b':'
        && bytes[10] == b'.'
        && hex_positions
            .into_iter()
            .all(|i| bytes[i].is_ascii_hexdigit())
}

/// Exact program and argument vector passed to `Command::new` (never via a shell).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkexecLaunchSpec {
    pub program: String,
    pub args: Vec<String>,
}

/// Builds the fixed `pkexec` argv for the root-owned `/usr/local/libexec/gpu-counters` helper.
pub fn build_pkexec_launch_spec(slot: &str) -> Result<PkexecLaunchSpec, String> {
    if !is_valid_pci_slot(slot) {
        return Err(format!("invalid PCI slot '{slot}' (expected DDDD:BB:DD.F)"));
    }
    Ok(PkexecLaunchSpec {
        program: PKEXEC_BIN.to_string(),
        args: vec![
            COUNTERS_HELPER_PATH.to_string(),
            "serve".to_string(),
            "--slot".to_string(),
            slot.to_string(),
            "--window-ms".to_string(),
            COUNTERS_WINDOW_MS_ARG.to_string(),
            "--ttl-min".to_string(),
            COUNTERS_TTL_MIN_ARG.to_string(),
        ],
    })
}

/// Lifecycle state of the in-app root counter enable flow, exposed on `observer_live`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CountersEnableState {
    Absent,
    Starting,
    Running,
    Cancelled,
    Denied,
    Failed,
}

/// Status returned by `counters_enable()` and reported on every live `observer_live` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountersEnableStatus {
    pub state: CountersEnableState,
    pub message: Option<String>,
}

impl CountersEnableStatus {
    pub fn absent() -> Self {
        Self {
            state: CountersEnableState::Absent,
            message: None,
        }
    }

    pub fn starting() -> Self {
        Self {
            state: CountersEnableState::Starting,
            message: None,
        }
    }

    pub fn running() -> Self {
        Self {
            state: CountersEnableState::Running,
            message: None,
        }
    }

    pub fn cancelled(msg: impl Into<String>) -> Self {
        Self {
            state: CountersEnableState::Cancelled,
            message: Some(msg.into()),
        }
    }

    pub fn denied(msg: impl Into<String>) -> Self {
        Self {
            state: CountersEnableState::Denied,
            message: Some(msg.into()),
        }
    }

    pub fn failed(msg: impl Into<String>) -> Self {
        Self {
            state: CountersEnableState::Failed,
            message: Some(msg.into()),
        }
    }
}

/// Maps a `pkexec` child exit status code to a plain user-facing enable outcome.
pub fn map_pkexec_exit_code(exit_code: Option<i32>) -> CountersEnableStatus {
    match exit_code {
        Some(126) => CountersEnableStatus::cancelled("Password prompt cancelled."),
        Some(127) => CountersEnableStatus::denied("Authentication failed or not authorised."),
        Some(3) => CountersEnableStatus::failed(
            "Counter service could not start: another GPU profiler is active.",
        ),
        Some(0) => {
            CountersEnableStatus::failed("Counter service exited before opening its socket.")
        }
        Some(code) => {
            CountersEnableStatus::failed(format!("Counter service failed to start (exit {code})."))
        }
        None => CountersEnableStatus::failed("Counter service stopped unexpectedly."),
    }
}

/// Resolves the small launcher log file inside the app's state directory.
pub fn enable_log_path(log_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = log_dir?;
    let state_dir = if dir.file_name().and_then(|n| n.to_str()) == Some("gpu-logs") {
        dir.parent().unwrap_or(dir)
    } else {
        dir
    };
    Some(state_dir.join(ENABLE_LOG_FILENAME))
}

fn open_enable_log(path: &Path) -> io::Result<(File, File)> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let out = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    let err = out.try_clone()?;
    Ok((out, err))
}

/// Returns `true` when `path` currently exists as a Unix domain socket.
pub fn is_socket_present(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false)
}

/// Result of a non-blocking poll on a spawned child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildPoll {
    Running,
    Exited(Option<i32>),
}

/// Seam around `std::process::Child` so lifecycle tests never execute `pkexec`.
pub trait SpawnedChild: Send + 'static {
    fn try_poll(&mut self) -> io::Result<ChildPoll>;
    fn wait_for_exit(&mut self);
}

/// Seam around `std::process::Command::spawn`.
pub trait ProcessSpawner: Send + Sync {
    fn spawn(
        &self,
        spec: &PkexecLaunchSpec,
        log_path: Option<&Path>,
    ) -> io::Result<Box<dyn SpawnedChild>>;
}

struct RealChild {
    child: Child,
}

impl SpawnedChild for RealChild {
    fn try_poll(&mut self) -> io::Result<ChildPoll> {
        match self.child.try_wait()? {
            Some(status) => Ok(ChildPoll::Exited(status.code())),
            None => Ok(ChildPoll::Running),
        }
    }

    fn wait_for_exit(&mut self) {
        let _ = self.child.wait();
    }
}

/// Production spawner invoking `pkexec` directly (no shell, stdin null, stdout/stderr logged).
pub struct RealProcessSpawner;

impl ProcessSpawner for RealProcessSpawner {
    fn spawn(
        &self,
        spec: &PkexecLaunchSpec,
        log_path: Option<&Path>,
    ) -> io::Result<Box<dyn SpawnedChild>> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args).stdin(Stdio::null());
        match log_path.and_then(|p| open_enable_log(p).ok()) {
            Some((out, err)) => {
                cmd.stdout(Stdio::from(out)).stderr(Stdio::from(err));
            }
            None => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        let child = cmd.spawn()?;
        Ok(Box::new(RealChild { child }))
    }
}

type BoolCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// Coordinates single-flight `pkexec` launches and live status reporting for `observer_live`.
pub struct CountersEnableManager {
    status: Arc<Mutex<CountersEnableStatus>>,
    spawner: Arc<dyn ProcessSpawner>,
    socket_path: PathBuf,
    socket_ready: BoolCheck,
    is_connected: BoolCheck,
    log_path: Option<PathBuf>,
    timeout: Duration,
    poll_interval: Duration,
}

impl CountersEnableManager {
    pub fn new_system(
        socket_path: PathBuf,
        counters: Arc<CountersClient>,
        log_dir: Option<&Path>,
    ) -> Self {
        let client_conn = Arc::clone(&counters);
        let is_connected: BoolCheck = Arc::new(move || client_conn.is_connected());

        let client_ready = Arc::clone(&counters);
        let sock_ready = socket_path.clone();
        let socket_ready: BoolCheck = Arc::new(move || {
            if client_ready.is_connected() {
                return true;
            }
            if is_socket_present(&sock_ready) {
                client_ready.wake_reconnect();
            }
            false
        });

        Self {
            status: Arc::new(Mutex::new(CountersEnableStatus::absent())),
            spawner: Arc::new(RealProcessSpawner),
            socket_path,
            socket_ready,
            is_connected,
            log_path: enable_log_path(log_dir),
            timeout: ENABLE_SOCKET_TIMEOUT,
            poll_interval: WATCH_POLL_INTERVAL,
        }
    }

    #[cfg(test)]
    pub fn with_test_hooks(
        socket_path: PathBuf,
        spawner: Arc<dyn ProcessSpawner>,
        socket_ready: BoolCheck,
        is_connected: BoolCheck,
        log_path: Option<PathBuf>,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Self {
        Self {
            status: Arc::new(Mutex::new(CountersEnableStatus::absent())),
            spawner,
            socket_path,
            socket_ready,
            is_connected,
            log_path,
            timeout,
            poll_interval,
        }
    }

    /// Returns the current status for `observer_live`, reconciling with live socket state.
    pub fn status(&self) -> CountersEnableStatus {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if (self.is_connected)() {
            if guard.state != CountersEnableState::Running {
                *guard = CountersEnableStatus::running();
            }
            return guard.clone();
        }
        if guard.state == CountersEnableState::Running && !is_socket_present(&self.socket_path) {
            *guard = CountersEnableStatus::absent();
        }
        guard.clone()
    }

    /// Starts the root counter service via `pkexec`, returning `starting` at once.
    /// Does nothing while already `starting` or `running`.
    pub fn enable(&self, slot: Option<&str>) -> CountersEnableStatus {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if (self.is_connected)() {
            *guard = CountersEnableStatus::running();
            return guard.clone();
        }
        if guard.state == CountersEnableState::Starting {
            return guard.clone();
        }
        if guard.state == CountersEnableState::Running && is_socket_present(&self.socket_path) {
            return guard.clone();
        }

        let Some(slot) = slot else {
            let err = CountersEnableStatus::failed("No AMD GPU detected.");
            *guard = err.clone();
            return err;
        };

        let spec = match build_pkexec_launch_spec(slot) {
            Ok(s) => s,
            Err(msg) => {
                let err = CountersEnableStatus::failed(msg);
                *guard = err.clone();
                return err;
            }
        };

        let mut child = match self.spawner.spawn(&spec, self.log_path.as_deref()) {
            Ok(c) => c,
            Err(err) => {
                let msg = if err.kind() == io::ErrorKind::NotFound {
                    "pkexec is not installed on this system.".to_string()
                } else {
                    format!("Could not launch pkexec: {err}")
                };
                let st = CountersEnableStatus::failed(msg);
                *guard = st.clone();
                return st;
            }
        };

        *guard = CountersEnableStatus::starting();
        let starting = guard.clone();
        drop(guard);

        // Detached thread: never joined on app shutdown so closing the window exits
        // immediately while the root service lives out its 15-minute idle TTL.
        let status_arc = Arc::clone(&self.status);
        let socket_ready = Arc::clone(&self.socket_ready);
        let timeout = self.timeout;
        let poll_interval = self.poll_interval;
        let spawn_res = thread::Builder::new()
            .name("counters-enable-watch".to_string())
            .spawn(move || {
                let deadline = Instant::now() + timeout;
                loop {
                    if (socket_ready)() {
                        *status_arc.lock().unwrap_or_else(|e| e.into_inner()) =
                            CountersEnableStatus::running();
                        child.wait_for_exit();
                        return;
                    }
                    match child.try_poll() {
                        Ok(ChildPoll::Exited(code)) => {
                            let next = map_pkexec_exit_code(code);
                            *status_arc.lock().unwrap_or_else(|e| e.into_inner()) = next;
                            return;
                        }
                        Ok(ChildPoll::Running) => {}
                        Err(err) => {
                            *status_arc.lock().unwrap_or_else(|e| e.into_inner()) =
                                CountersEnableStatus::failed(format!(
                                    "Error monitoring counter service: {err}"
                                ));
                            return;
                        }
                    }
                    if Instant::now() >= deadline {
                        *status_arc.lock().unwrap_or_else(|e| e.into_inner()) =
                            CountersEnableStatus::failed(
                                "Timed out waiting for the counter service to start.",
                            );
                        child.wait_for_exit();
                        return;
                    }
                    thread::sleep(poll_interval);
                }
            });

        if let Err(err) = spawn_res {
            let st = CountersEnableStatus::failed(format!(
                "Could not start counter service watcher: {err}"
            ));
            *self.status.lock().unwrap_or_else(|e| e.into_inner()) = st.clone();
            return st;
        }

        starting
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn build_pkexec_launch_spec_uses_exact_fixed_argv() {
        let spec = build_pkexec_launch_spec("0000:03:00.0").expect("valid slot");
        assert_eq!(spec.program, "/usr/bin/pkexec");
        assert_eq!(
            spec.args,
            vec![
                "/usr/local/libexec/gpu-counters",
                "serve",
                "--slot",
                "0000:03:00.0",
                "--window-ms",
                "100",
                "--ttl-min",
                "15",
            ]
        );
        assert!(
            !spec.args[0].contains(".local/bin"),
            "must never execute user-writable ~/.local/bin helper"
        );
    }

    #[test]
    fn slot_validation_rejects_bad_input() {
        assert!(is_valid_pci_slot("0000:03:00.0"));
        assert!(is_valid_pci_slot("0001:ab:cd.7"));
        assert!(is_valid_pci_slot("0000:FF:1F.0"));

        let bad_slots = [
            "",
            "0000:03:00",
            "0000:03:00.00",
            "0000:03:00.0 ",
            " 0000:03:00.0",
            "../03:00.0",
            "0000:03:00.0;id",
            "--help",
            "0000-03-00.0",
            "0000:03:00:0",
            "0000:03:00.g",
            "/usr/bin/sh",
            "0000:03:00.0\n",
        ];
        for bad in bad_slots {
            assert!(!is_valid_pci_slot(bad), "slot should be rejected: {bad:?}");
            assert!(
                build_pkexec_launch_spec(bad).is_err(),
                "builder should reject: {bad:?}"
            );
        }
    }

    #[test]
    fn exit_code_mapping_covers_cancel_deny_and_failures() {
        let c = map_pkexec_exit_code(Some(126));
        assert_eq!(c.state, CountersEnableState::Cancelled);
        assert!(c.message.as_deref().unwrap_or("").contains("cancel"));

        let d = map_pkexec_exit_code(Some(127));
        assert_eq!(d.state, CountersEnableState::Denied);
        assert!(d.message.as_deref().unwrap_or("").contains("Auth"));

        let conflict = map_pkexec_exit_code(Some(3));
        assert_eq!(conflict.state, CountersEnableState::Failed);
        assert!(
            conflict
                .message
                .as_deref()
                .unwrap_or("")
                .contains("profiler")
        );

        let ok_early = map_pkexec_exit_code(Some(0));
        assert_eq!(ok_early.state, CountersEnableState::Failed);

        let other = map_pkexec_exit_code(Some(1));
        assert_eq!(other.state, CountersEnableState::Failed);
        assert!(other.message.as_deref().unwrap_or("").contains("1"));

        let sig = map_pkexec_exit_code(None);
        assert_eq!(sig.state, CountersEnableState::Failed);
    }

    #[test]
    fn enable_log_path_places_log_in_app_state_dir() {
        assert_eq!(
            enable_log_path(Some(Path::new(
                "/home/user/.local/state/gpu-observer/gpu-logs"
            ))),
            Some(PathBuf::from(
                "/home/user/.local/state/gpu-observer/counters-enable.log"
            ))
        );
        assert_eq!(
            enable_log_path(Some(Path::new("/tmp/custom-state"))),
            Some(PathBuf::from("/tmp/custom-state/counters-enable.log"))
        );
        assert_eq!(enable_log_path(None), None);
    }

    struct FakeChild {
        exit_after_polls: usize,
        polls: usize,
        exit_code: Option<i32>,
        stay_running: bool,
    }

    impl SpawnedChild for FakeChild {
        fn try_poll(&mut self) -> io::Result<ChildPoll> {
            self.polls += 1;
            if !self.stay_running && self.polls >= self.exit_after_polls {
                Ok(ChildPoll::Exited(self.exit_code))
            } else {
                Ok(ChildPoll::Running)
            }
        }

        fn wait_for_exit(&mut self) {}
    }

    struct FakeSpawner {
        spawn_count: Arc<AtomicUsize>,
        recorded_specs: Arc<Mutex<Vec<PkexecLaunchSpec>>>,
        next_exit_code: Option<i32>,
        exit_after_polls: usize,
        stay_running: bool,
    }

    impl ProcessSpawner for FakeSpawner {
        fn spawn(
            &self,
            spec: &PkexecLaunchSpec,
            _log_path: Option<&Path>,
        ) -> io::Result<Box<dyn SpawnedChild>> {
            self.spawn_count.fetch_add(1, Ordering::SeqCst);
            self.recorded_specs.lock().unwrap().push(spec.clone());
            Ok(Box::new(FakeChild {
                exit_after_polls: self.exit_after_polls,
                polls: 0,
                exit_code: self.next_exit_code,
                stay_running: self.stay_running,
            }))
        }
    }

    fn wait_until_state(
        mgr: &CountersEnableManager,
        expected: CountersEnableState,
    ) -> CountersEnableStatus {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let st = mgr.status();
            if st.state == expected {
                return st;
            }
            thread::sleep(Duration::from_millis(5));
        }
        mgr.status()
    }

    #[test]
    fn enable_transitions_to_running_and_ignores_second_click() {
        let spawns = Arc::new(AtomicUsize::new(0));
        let specs = Arc::new(Mutex::new(Vec::new()));
        let spawner = Arc::new(FakeSpawner {
            spawn_count: Arc::clone(&spawns),
            recorded_specs: Arc::clone(&specs),
            next_exit_code: None,
            exit_after_polls: 0,
            stay_running: true,
        });
        let ready = Arc::new(AtomicBool::new(false));
        let connected = Arc::new(AtomicBool::new(false));

        let ready_flag = Arc::clone(&ready);
        let conn_flag = Arc::clone(&connected);
        let mgr = CountersEnableManager::with_test_hooks(
            PathBuf::from("/nonexistent/gpu-counters.sock"),
            spawner,
            Arc::new(move || ready_flag.load(Ordering::SeqCst)),
            Arc::new(move || conn_flag.load(Ordering::SeqCst)),
            None,
            Duration::from_secs(2),
            Duration::from_millis(5),
        );

        assert_eq!(mgr.status().state, CountersEnableState::Absent);

        let first = mgr.enable(Some("0000:03:00.0"));
        assert_eq!(first.state, CountersEnableState::Starting);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);

        // Second click while starting does nothing.
        let second = mgr.enable(Some("0000:03:00.0"));
        assert_eq!(second.state, CountersEnableState::Starting);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);

        // Socket appears and client connects -> transitions to Running.
        ready.store(true, Ordering::SeqCst);
        connected.store(true, Ordering::SeqCst);
        let running = wait_until_state(&mgr, CountersEnableState::Running);
        assert_eq!(running.state, CountersEnableState::Running);

        // Second click while running does nothing.
        let third = mgr.enable(Some("0000:03:00.0"));
        assert_eq!(third.state, CountersEnableState::Running);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);

        // When client disconnects and socket is gone, status returns to Absent.
        connected.store(false, Ordering::SeqCst);
        assert_eq!(mgr.status().state, CountersEnableState::Absent);

        let recorded = specs.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0],
            build_pkexec_launch_spec("0000:03:00.0").unwrap()
        );
    }

    #[test]
    fn enable_reports_cancelled_denied_and_timeout() {
        for (code, expected) in [
            (Some(126), CountersEnableState::Cancelled),
            (Some(127), CountersEnableState::Denied),
            (Some(1), CountersEnableState::Failed),
        ] {
            let spawner = Arc::new(FakeSpawner {
                spawn_count: Arc::new(AtomicUsize::new(0)),
                recorded_specs: Arc::new(Mutex::new(Vec::new())),
                next_exit_code: code,
                exit_after_polls: 2,
                stay_running: false,
            });
            let mgr = CountersEnableManager::with_test_hooks(
                PathBuf::from("/nonexistent/gpu-counters.sock"),
                spawner,
                Arc::new(|| false),
                Arc::new(|| false),
                None,
                Duration::from_secs(2),
                Duration::from_millis(5),
            );
            assert_eq!(
                mgr.enable(Some("0000:03:00.0")).state,
                CountersEnableState::Starting
            );
            let done = wait_until_state(&mgr, expected);
            assert_eq!(done.state, expected);
            assert!(done.message.is_some());
        }

        // Timeout when socket never appears and child never exits.
        let spawner = Arc::new(FakeSpawner {
            spawn_count: Arc::new(AtomicUsize::new(0)),
            recorded_specs: Arc::new(Mutex::new(Vec::new())),
            next_exit_code: None,
            exit_after_polls: 0,
            stay_running: true,
        });
        let mgr = CountersEnableManager::with_test_hooks(
            PathBuf::from("/nonexistent/gpu-counters.sock"),
            spawner,
            Arc::new(|| false),
            Arc::new(|| false),
            None,
            Duration::from_millis(30),
            Duration::from_millis(5),
        );
        assert_eq!(
            mgr.enable(Some("0000:03:00.0")).state,
            CountersEnableState::Starting
        );
        let timed_out = wait_until_state(&mgr, CountersEnableState::Failed);
        assert_eq!(timed_out.state, CountersEnableState::Failed);
        assert!(
            timed_out
                .message
                .as_deref()
                .unwrap_or("")
                .contains("Timed out")
        );
    }

    #[test]
    fn enable_rejects_missing_or_invalid_slot_without_spawning() {
        let spawns = Arc::new(AtomicUsize::new(0));
        let spawner = Arc::new(FakeSpawner {
            spawn_count: Arc::clone(&spawns),
            recorded_specs: Arc::new(Mutex::new(Vec::new())),
            next_exit_code: None,
            exit_after_polls: 0,
            stay_running: true,
        });
        let mgr = CountersEnableManager::with_test_hooks(
            PathBuf::from("/nonexistent/gpu-counters.sock"),
            spawner,
            Arc::new(|| false),
            Arc::new(|| false),
            None,
            Duration::from_secs(1),
            Duration::from_millis(5),
        );
        assert_eq!(mgr.enable(None).state, CountersEnableState::Failed);
        assert_eq!(
            mgr.enable(Some("../bad")).state,
            CountersEnableState::Failed
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
    }
}
