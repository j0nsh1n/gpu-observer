//! `gpu-counters serve`: Unix socket server, signal handling, sleep-when-idle
//! lifecycle, TTL, and alternating L2/PCIe counter loop.

use std::ffi::CString;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::backend::{
    CounterPair, CounterSession, DEFAULT_WATCHDOG_TIMEOUT, HardwareBackend, RealHardwareBackend,
    SessionError,
};
use crate::preflight::{
    DEFAULT_LOCKDOWN_PATH, DEFAULT_PROC_ROOT, check_euid_is_root, check_lockdown_file,
    current_euid, resolve_group_gid, scan_proc_for_conflicts,
};
use crate::protocol::{DEFAULT_SOCKET_PATH, MAX_CLIENT_RX_BYTES, Sample, now_unix_ms};

pub const EXIT_CODE_OK: u8 = 0;
pub const EXIT_CODE_ERROR: u8 = 1;
pub const EXIT_CODE_CONFLICT: u8 = 3;
pub const EXIT_CODE_WATCHDOG: u8 = 4;

const MAX_CLIENTS: usize = 32;
const SLEEP_POLL_MS: i32 = 50;
const WINDOW_SLICE: Duration = Duration::from_millis(25);

static SIGNAL_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    SIGNAL_STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() -> Result<(), String> {
    SIGNAL_STOP.store(false, Ordering::SeqCst);
    unsafe {
        // Ignore SIGPIPE so broken client sockets return EPIPE cleanly.
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);

        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_termination_signal as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;

        for sig in [libc::SIGINT, libc::SIGTERM] {
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                return Err(format!(
                    "failed to install signal handler for signal {sig}: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ServeConfig {
    pub slot: String,
    pub window_ms: u32,
    pub ttl: Duration,
    pub watchdog: Duration,
    pub socket_path: PathBuf,
    pub group_gid: Option<u32>,
    pub chown_socket: bool,
    pub proc_root: PathBuf,
    pub self_pid: Option<u32>,
    /// How many counting windows between periodic `/proc` conflict rescans.
    pub proc_recheck_every: u32,
}

impl ServeConfig {
    pub fn production(slot: String, window_ms: u32, ttl_min: u32, group_gid: u32) -> Self {
        let recheck_every = (1000u32 / window_ms.max(1)).max(1);
        Self {
            slot,
            window_ms,
            ttl: Duration::from_secs(u64::from(ttl_min) * 60),
            watchdog: DEFAULT_WATCHDOG_TIMEOUT,
            socket_path: PathBuf::from(DEFAULT_SOCKET_PATH),
            group_gid: Some(group_gid),
            chown_socket: true,
            proc_root: PathBuf::from(DEFAULT_PROC_ROOT),
            self_pid: Some(std::process::id()),
            proc_recheck_every: recheck_every,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Signal,
    Ttl,
    Conflict(String),
    Watchdog(String),
    Error(String),
}

impl StopReason {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Signal | Self::Ttl => EXIT_CODE_OK,
            Self::Conflict(_) => EXIT_CODE_CONFLICT,
            Self::Watchdog(_) => EXIT_CODE_WATCHDOG,
            Self::Error(_) => EXIT_CODE_ERROR,
        }
    }

    pub fn description(&self) -> String {
        match self {
            Self::Signal => "signal".to_string(),
            Self::Ttl => "ttl".to_string(),
            Self::Conflict(m) => format!("conflict: {m}"),
            Self::Watchdog(m) => format!("watchdog: {m}"),
            Self::Error(m) => format!("error: {m}"),
        }
    }
}

struct ClientConn {
    stream: UnixStream,
    rx_bytes: usize,
}

/// Non-blocking Unix domain socket listener + client fan-out with RAII unlink.
struct SocketServer {
    listener: UnixListener,
    socket_path: PathBuf,
    clients: Vec<ClientConn>,
}

fn chown_path(path: &Path, uid: u32, gid: u32) -> Result<(), String> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("invalid path containing NUL: {}", path.display()))?;
    let rc = unsafe { libc::chown(c_path.as_ptr(), uid, gid) };
    if rc != 0 {
        return Err(format!(
            "chown({}, {uid}, {gid}) failed: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

impl SocketServer {
    fn bind(
        socket_path: &Path,
        group_gid: Option<u32>,
        chown_socket: bool,
    ) -> Result<Self, String> {
        let dir = socket_path
            .parent()
            .ok_or_else(|| format!("socket path has no parent: {}", socket_path.display()))?;
        fs::create_dir_all(dir)
            .map_err(|e| format!("failed to create socket dir {}: {e}", dir.display()))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o750))
            .map_err(|e| format!("failed to chmod 0750 {}: {e}", dir.display()))?;
        if chown_socket && let Some(gid) = group_gid {
            chown_path(dir, 0, gid)?;
        }

        match fs::symlink_metadata(socket_path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() {
                    return Err(format!(
                        "refusing to replace non-socket path {}",
                        socket_path.display()
                    ));
                }
                if UnixStream::connect(socket_path).is_ok() {
                    return Err(format!(
                        "another gpu-counters serve instance is already listening on {}",
                        socket_path.display()
                    ));
                }
                fs::remove_file(socket_path).map_err(|e| {
                    format!(
                        "failed to remove stale socket {}: {e}",
                        socket_path.display()
                    )
                })?;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "failed to inspect socket path {}: {e}",
                    socket_path.display()
                ));
            }
        }

        let listener = UnixListener::bind(socket_path)
            .map_err(|e| format!("failed to bind socket {}: {e}", socket_path.display()))?;
        if let Err(e) = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o660)) {
            let _ = fs::remove_file(socket_path);
            return Err(format!(
                "failed to chmod 0660 {}: {e}",
                socket_path.display()
            ));
        }
        if chown_socket
            && let Some(gid) = group_gid
            && let Err(e) = chown_path(socket_path, 0, gid)
        {
            let _ = fs::remove_file(socket_path);
            return Err(e);
        }
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed to set socket nonblocking: {e}"))?;

        Ok(Self {
            listener,
            socket_path: socket_path.to_path_buf(),
            clients: Vec::new(),
        })
    }

    fn client_count(&self) -> usize {
        self.clients.len()
    }

    fn accept_pending(&mut self) -> usize {
        let mut accepted = 0usize;
        loop {
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    if self.clients.len() >= MAX_CLIENTS {
                        drop(stream);
                        continue;
                    }
                    if stream.set_nonblocking(true).is_ok() {
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
                        self.clients.push(ClientConn {
                            stream,
                            rx_bytes: 0,
                        });
                        accepted += 1;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        accepted
    }

    /// Drains any bytes sent by clients (ignored per protocol), closing any client
    /// that sends more than `MAX_CLIENT_RX_BYTES` (1 KiB) or hits EOF/error.
    fn drain_clients(&mut self) {
        let mut buf = [0u8; 512];
        self.clients.retain_mut(|client| {
            loop {
                match client.stream.read(&mut buf) {
                    Ok(0) => return false,
                    Ok(n) => {
                        client.rx_bytes = client.rx_bytes.saturating_add(n);
                        if client.rx_bytes > MAX_CLIENT_RX_BYTES {
                            return false;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                    Err(_) => return false,
                }
            }
        });
    }

    fn broadcast_sample(&mut self, sample: &Sample) {
        if self.clients.is_empty() {
            return;
        }
        let Ok(line) = sample.to_json_line() else {
            return;
        };
        let bytes = line.as_bytes();
        self.clients
            .retain_mut(|client| write_all_nonblocking(&mut client.stream, bytes));
    }

    fn poll_for_activity(&self, timeout_ms: i32) {
        let mut fds = Vec::with_capacity(1 + self.clients.len());
        fds.push(libc::pollfd {
            fd: self.listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for c in &self.clients {
            fds.push(libc::pollfd {
                fd: c.stream.as_raw_fd(),
                events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                revents: 0,
            });
        }
        unsafe {
            let _ = libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms);
        }
    }
}

impl Drop for SocketServer {
    fn drop(&mut self) {
        self.clients.clear();
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn write_all_nonblocking(stream: &mut UnixStream, mut data: &[u8]) -> bool {
    let deadline = Instant::now() + Duration::from_millis(50);
    while !data.is_empty() {
        match stream.write(data) {
            Ok(0) => return false,
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return false,
        }
    }
    true
}

fn is_shutdown(ext_flag: &Arc<AtomicBool>) -> bool {
    ext_flag.load(Ordering::SeqCst) || SIGNAL_STOP.load(Ordering::SeqCst)
}

/// Runs the production `gpu-counters serve` command after all preflight checks.
pub fn run_serve_production(
    slot: String,
    window_ms: u32,
    ttl_min: u32,
    group: Option<String>,
) -> Result<u8, String> {
    check_euid_is_root(current_euid())?;
    check_lockdown_file(Path::new(DEFAULT_LOCKDOWN_PATH))?;
    let sudo_gid = std::env::var("SUDO_GID").ok();
    let pkexec_uid = std::env::var("PKEXEC_UID").ok();
    let gid = resolve_group_gid(group.as_deref(), sudo_gid.as_deref(), pkexec_uid.as_deref())?;
    scan_proc_for_conflicts(Path::new(DEFAULT_PROC_ROOT), Some(std::process::id()))?;

    install_signal_handlers()?;

    let backend = RealHardwareBackend::open_for_slot(&slot)?;
    let config = ServeConfig::production(slot, window_ms, ttl_min, gid);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let reason = run_serve_with_backend(config, backend, stop_flag)?;
    eprintln!("gpu-counters serve: stopped ({})", reason.description());
    Ok(reason.exit_code())
}

/// Core testable server loop accepting any `HardwareBackend` and an external
/// shutdown flag (in addition to `SIGINT`/`SIGTERM`).
pub fn run_serve_with_backend<B: HardwareBackend>(
    config: ServeConfig,
    backend: B,
    shutdown_flag: Arc<AtomicBool>,
) -> Result<StopReason, String> {
    let mut session = CounterSession::new(backend, config.watchdog);

    // Verify registers are clean and save defaults before opening the socket.
    session
        .probe_and_save_initial()
        .map_err(|e| format!("startup hardware check failed: {e}"))?;

    let mut server =
        SocketServer::bind(&config.socket_path, config.group_gid, config.chown_socket)?;

    let half_window = Duration::from_micros(u64::from(config.window_ms) * 500);
    let mut pair = CounterPair::L2Fabric;
    let mut idle_since = Instant::now();
    let mut windows_since_proc_check: u32 = 0;

    loop {
        if is_shutdown(&shutdown_flag) {
            server.broadcast_sample(&Sample::stopped(
                now_unix_ms(),
                config.window_ms,
                &config.slot,
                "signal",
            ));
            let _ = session.disarm_and_release();
            return Ok(StopReason::Signal);
        }

        server.accept_pending();
        server.drain_clients();

        if server.client_count() == 0 {
            if session.is_armed() || session.is_gfxoff_held() {
                if let Err(e) = session.disarm_and_release() {
                    return Ok(StopReason::Error(format!("restore on idle failed: {e}")));
                }
                idle_since = Instant::now();
            }

            if idle_since.elapsed() >= config.ttl {
                return Ok(StopReason::Ttl);
            }

            let remaining = config.ttl.saturating_sub(idle_since.elapsed());
            let poll_ms = i32::try_from(remaining.as_millis().min(SLEEP_POLL_MS as u128))
                .unwrap_or(SLEEP_POLL_MS)
                .max(1);
            server.poll_for_activity(poll_ms);
            continue;
        }

        // At least one client is connected.
        if !session.is_armed() {
            if let Err(msg) = scan_proc_for_conflicts(&config.proc_root, config.self_pid) {
                server.broadcast_sample(&Sample::conflict(
                    now_unix_ms(),
                    config.window_ms,
                    &config.slot,
                    &msg,
                ));
                let _ = session.disarm_and_release();
                return Ok(StopReason::Conflict(msg));
            }

            if let Err(err) = session.arm() {
                return Ok(handle_session_error(
                    &mut server,
                    &mut session,
                    &config,
                    err,
                ));
            }

            pair = CounterPair::L2Fabric;
            windows_since_proc_check = 0;
            server.broadcast_sample(&Sample::starting(
                now_unix_ms(),
                config.window_ms,
                &config.slot,
            ));
        } else if config.proc_recheck_every > 0
            && windows_since_proc_check >= config.proc_recheck_every
        {
            windows_since_proc_check = 0;
            if let Err(msg) = scan_proc_for_conflicts(&config.proc_root, config.self_pid) {
                server.broadcast_sample(&Sample::conflict(
                    now_unix_ms(),
                    config.window_ms,
                    &config.slot,
                    &msg,
                ));
                let _ = session.disarm_and_release();
                return Ok(StopReason::Conflict(msg));
            }
        }

        let pw = match session.start_window(pair) {
            Ok(pw) => pw,
            Err(err) => {
                return Ok(handle_session_error(
                    &mut server,
                    &mut session,
                    &config,
                    err,
                ));
            }
        };

        // Wait for the active half-window while staying responsive to signals
        // and client connect/disconnect events.
        let deadline = Instant::now() + half_window;
        loop {
            if is_shutdown(&shutdown_flag) {
                server.broadcast_sample(&Sample::stopped(
                    now_unix_ms(),
                    config.window_ms,
                    &config.slot,
                    "signal",
                ));
                let _ = session.disarm_and_release();
                return Ok(StopReason::Signal);
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let rem = deadline.saturating_duration_since(now).min(WINDOW_SLICE);
            let poll_ms = i32::try_from(rem.as_millis()).unwrap_or(1).max(1);
            server.poll_for_activity(poll_ms);
            server.accept_pending();
            server.drain_clients();
            if server.client_count() == 0 {
                break;
            }
        }

        if server.client_count() == 0 {
            if let Err(e) = session.disarm_and_release() {
                return Ok(StopReason::Error(format!(
                    "restore on disconnect failed: {e}"
                )));
            }
            idle_since = Instant::now();
            continue;
        }

        let (c0_bytes, c1_bytes) = match session.finish_window(&pw) {
            Ok(pair_bytes) => pair_bytes,
            Err(err) => {
                return Ok(handle_session_error(
                    &mut server,
                    &mut session,
                    &config,
                    err,
                ));
            }
        };

        let sample = match pair {
            CounterPair::L2Fabric => Sample::counting_l2(
                now_unix_ms(),
                config.window_ms,
                &config.slot,
                c0_bytes,
                c1_bytes,
            ),
            CounterPair::PcieShader => Sample::counting_pcie(
                now_unix_ms(),
                config.window_ms,
                &config.slot,
                c0_bytes,
                c1_bytes,
            ),
        };

        server.accept_pending();
        server.drain_clients();
        server.broadcast_sample(&sample);

        pair = pair.next();
        windows_since_proc_check = windows_since_proc_check.saturating_add(1);
    }
}

fn handle_session_error<B: HardwareBackend>(
    server: &mut SocketServer,
    session: &mut CounterSession<B>,
    config: &ServeConfig,
    err: SessionError,
) -> StopReason {
    let reason = match err {
        SessionError::Conflict(msg) => {
            server.broadcast_sample(&Sample::conflict(
                now_unix_ms(),
                config.window_ms,
                &config.slot,
                &msg,
            ));
            StopReason::Conflict(msg)
        }
        SessionError::Watchdog(msg) => {
            server.broadcast_sample(&Sample::stopped(
                now_unix_ms(),
                config.window_ms,
                &config.slot,
                "watchdog",
            ));
            StopReason::Watchdog(msg)
        }
        SessionError::Io(msg) => {
            server.broadcast_sample(&Sample::stopped(
                now_unix_ms(),
                config.window_ms,
                &config.slot,
                format!("error {msg}"),
            ));
            StopReason::Error(msg)
        }
    };
    let _ = session.disarm_and_release();
    reason
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    use crate::allowlist::{
        REG_CP_PERFMON_CNTL_1, REG_EA_SE_PERFCOUNTER0_LO, REG_EA_SE_PERFCOUNTER0_SELECT,
        REG_EA_SE_PERFCOUNTER0_SELECT1, REG_EA_SE_PERFCOUNTER1_SELECT, REG_RLC_CGTT_MGCG_OVERRIDE,
    };
    use crate::backend::test_support::FakeBackend;
    use crate::backend::{DEFAULT_EA_SE_SELECT0, DEFAULT_EA_SE_SELECT0_1, DEFAULT_EA_SE_SELECT1};
    use crate::protocol::SampleState;

    use super::*;

    static NEXT_TEST_ID: AtomicUsize = AtomicUsize::new(1);

    fn test_paths(_tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::SeqCst);
        // Keep Unix socket path short to stay well under Linux's 108-byte SUN_LEN even with long TMPDIR.
        let root = std::env::temp_dir().join(format!("gc{id}"));
        let _ = fs::remove_dir_all(&root);
        let sock_dir = root.join("r");
        let proc_dir = root.join("p");
        fs::create_dir_all(&proc_dir).unwrap();
        let sock_path = sock_dir.join("s");
        (root, sock_path, proc_dir)
    }

    fn base_config(sock_path: PathBuf, proc_dir: PathBuf) -> ServeConfig {
        ServeConfig {
            slot: "0000:03:00.0".to_string(),
            window_ms: 20,
            ttl: Duration::from_secs(5),
            watchdog: Duration::from_millis(500),
            socket_path: sock_path,
            group_gid: None,
            chown_socket: false,
            proc_root: proc_dir,
            self_pid: None,
            proc_recheck_every: 1,
        }
    }

    fn wait_for_socket(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if path.exists() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("socket {} never appeared", path.display());
    }

    #[test]
    fn socket_permissions_multiplexing_idle_sleep_and_signal_shutdown() {
        let (root, sock_path, proc_dir) = test_paths("full");
        let fb = FakeBackend::new();
        let stop = Arc::new(AtomicBool::new(false));

        let cfg = base_config(sock_path.clone(), proc_dir);
        let fb_srv = fb.clone();
        let stop_srv = Arc::clone(&stop);
        let handle = thread::spawn(move || run_serve_with_backend(cfg, fb_srv, stop_srv));

        wait_for_socket(&sock_path);

        // Verify directory 0750 and socket 0660 permissions.
        let dir_mode = fs::metadata(sock_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let sock_mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o750);
        assert_eq!(sock_mode, 0o660);

        // While no client is connected, server sleeps with GFXOFF released & MGCG untouched.
        assert!(fb.state.lock().unwrap().gfxoff_enabled);
        assert_eq!(
            fb.state.lock().unwrap().regs[&REG_RLC_CGTT_MGCG_OVERRIDE],
            0x40
        );

        // Connect client 1 and read starting + L2 + PCIe samples.
        let stream = UnixStream::connect(&sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut samples: Vec<Sample> = Vec::new();
        for _ in 0..3 {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            samples.push(serde_json::from_str(&line).unwrap());
        }

        assert_eq!(samples[0].state, SampleState::Starting);
        assert_eq!(samples[1].state, SampleState::Counting);
        assert_eq!(samples[1].l2_fabric_rd_bytes, Some(32 * 1000 * 32 * 2));
        assert_eq!(samples[1].l2_fabric_wr_bytes, Some(32 * 500 * 32 * 2));
        assert_eq!(samples[1].pcie_shader_rd_bytes, None);
        assert_eq!(samples[1].pcie_shader_wr_bytes, None);
        assert!(samples[1].multiplexed);

        assert_eq!(samples[2].state, SampleState::Counting);
        assert_eq!(samples[2].l2_fabric_rd_bytes, None);
        assert_eq!(samples[2].l2_fabric_wr_bytes, None);
        assert_eq!(samples[2].pcie_shader_rd_bytes, Some(32 * 200 * 32 * 2));
        assert_eq!(samples[2].pcie_shader_wr_bytes, Some(32 * 100 * 32 * 2));

        // Disconnect client -> server must disarm, restore MGCG, and release GFXOFF.
        drop(reader);
        let sleep_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < sleep_deadline {
            let st = fb.state.lock().unwrap();
            if st.gfxoff_enabled && st.regs[&REG_RLC_CGTT_MGCG_OVERRIDE] == 0x40 {
                break;
            }
            drop(st);
            thread::sleep(Duration::from_millis(10));
        }
        {
            let st = fb.state.lock().unwrap();
            assert!(
                st.gfxoff_enabled,
                "server did not release GFXOFF while idle"
            );
            assert_eq!(st.regs[&REG_RLC_CGTT_MGCG_OVERRIDE], 0x40);
        }

        // Reconnect client 2 -> server resumes counting and sends stopped(signal) on stop.
        let stream2 = UnixStream::connect(&sock_path).unwrap();
        stream2
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader2 = BufReader::new(stream2);
        let mut first = String::new();
        reader2.read_line(&mut first).unwrap();
        let s_resume: Sample = serde_json::from_str(&first).unwrap();
        assert_eq!(s_resume.state, SampleState::Starting);

        stop.store(true, Ordering::SeqCst);

        let mut saw_stopped = false;
        for _ in 0..10 {
            let mut line = String::new();
            let n = reader2.read_line(&mut line).unwrap_or(0);
            if n == 0 {
                break;
            }
            let s: Sample = serde_json::from_str(&line).unwrap();
            if s.state == SampleState::Stopped {
                assert_eq!(s.note.as_deref(), Some("signal"));
                saw_stopped = true;
                break;
            }
        }
        assert!(saw_stopped, "client did not receive stopped(signal) frame");

        let outcome = handle.join().unwrap().unwrap();
        assert_eq!(outcome, StopReason::Signal);
        assert_eq!(outcome.exit_code(), 0);
        assert!(
            !sock_path.exists(),
            "socket file should be unlinked on exit"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn client_sending_more_than_1_kib_is_disconnected() {
        let (root, sock_path, proc_dir) = test_paths("abuse");
        let fb = FakeBackend::new();
        let stop = Arc::new(AtomicBool::new(false));
        let cfg = base_config(sock_path.clone(), proc_dir);
        let stop_srv = Arc::clone(&stop);
        let handle = thread::spawn(move || run_serve_with_backend(cfg, fb, stop_srv));

        wait_for_socket(&sock_path);

        let mut stream = UnixStream::connect(&sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        // Send > 1 KiB of garbage; server must close our connection.
        stream.write_all(&vec![b'x'; 2048]).unwrap();
        stream.flush().unwrap();

        let mut buf = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut closed = false;
        while Instant::now() < deadline {
            let mut tmp = [0u8; 256];
            match stream.read(&mut tmp) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == ErrorKind::ConnectionReset => {
                    closed = true;
                    break;
                }
                Err(_) => break,
            }
        }
        assert!(closed, "server must close client sending > 1 KiB");

        stop.store(true, Ordering::SeqCst);
        let outcome = handle.join().unwrap().unwrap();
        assert_eq!(outcome, StopReason::Signal);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ttl_expires_when_no_client_connects() {
        let (root, sock_path, proc_dir) = test_paths("ttl");
        let fb = FakeBackend::new();
        let stop = Arc::new(AtomicBool::new(false));
        let mut cfg = base_config(sock_path.clone(), proc_dir);
        cfg.ttl = Duration::from_millis(80);

        let outcome = run_serve_with_backend(cfg, fb.clone(), stop).unwrap();
        assert_eq!(outcome, StopReason::Ttl);
        assert_eq!(outcome.exit_code(), 0);
        assert!(fb.state.lock().unwrap().gfxoff_enabled);
        assert!(!sock_path.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn conflict_during_window_sends_conflict_restores_and_exits_3() {
        let (root, sock_path, proc_dir) = test_paths("conflict");
        let fb = FakeBackend::new();
        // Stomp CP_PERFMON_CNTL_1 as soon as window 1 starts.
        fb.state.lock().unwrap().on_start_stomp = Some((REG_CP_PERFMON_CNTL_1, 0x0000_0000));
        let stop = Arc::new(AtomicBool::new(false));
        let cfg = base_config(sock_path.clone(), proc_dir);

        let fb_srv = fb.clone();
        let handle = thread::spawn(move || run_serve_with_backend(cfg, fb_srv, stop));

        wait_for_socket(&sock_path);
        let stream = UnixStream::connect(&sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(stream);

        let mut saw_conflict = false;
        for _ in 0..5 {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            if n == 0 {
                break;
            }
            let s: Sample = serde_json::from_str(&line).unwrap();
            if s.state == SampleState::Conflict {
                assert!(
                    s.note
                        .as_deref()
                        .unwrap_or("")
                        .contains("CP_PERFMON_CNTL_1")
                );
                saw_conflict = true;
                break;
            }
        }
        assert!(saw_conflict, "client must receive state=conflict frame");

        let outcome = handle.join().unwrap().unwrap();
        assert!(matches!(outcome, StopReason::Conflict(_)));
        assert_eq!(outcome.exit_code(), EXIT_CODE_CONFLICT);

        let st = fb.state.lock().unwrap();
        assert!(st.gfxoff_enabled);
        assert_eq!(st.regs[&REG_CP_PERFMON_CNTL_1], 0);
        assert_eq!(st.regs[&REG_RLC_CGTT_MGCG_OVERRIDE], 0x40);
        assert_eq!(
            st.regs[&REG_EA_SE_PERFCOUNTER0_SELECT],
            DEFAULT_EA_SE_SELECT0
        );
        assert_eq!(
            st.regs[&REG_EA_SE_PERFCOUNTER0_SELECT1],
            DEFAULT_EA_SE_SELECT0_1
        );
        assert_eq!(
            st.regs[&REG_EA_SE_PERFCOUNTER1_SELECT],
            DEFAULT_EA_SE_SELECT1
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn watchdog_stall_sends_stopped_watchdog_restores_and_exits_4() {
        let (root, sock_path, proc_dir) = test_paths("watchdog");
        let fb = FakeBackend::new();
        fb.state.lock().unwrap().stall_on_offset =
            Some((REG_EA_SE_PERFCOUNTER0_LO, Duration::from_millis(50)));
        let stop = Arc::new(AtomicBool::new(false));
        let mut cfg = base_config(sock_path.clone(), proc_dir);
        cfg.watchdog = Duration::from_millis(20);

        let fb_srv = fb.clone();
        let handle = thread::spawn(move || run_serve_with_backend(cfg, fb_srv, stop));

        wait_for_socket(&sock_path);
        let stream = UnixStream::connect(&sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(stream);

        let mut saw_watchdog = false;
        for _ in 0..5 {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            if n == 0 {
                break;
            }
            let s: Sample = serde_json::from_str(&line).unwrap();
            if s.state == SampleState::Stopped {
                assert_eq!(s.note.as_deref(), Some("watchdog"));
                saw_watchdog = true;
                break;
            }
        }
        assert!(saw_watchdog, "client must receive stopped(watchdog) frame");

        let outcome = handle.join().unwrap().unwrap();
        assert!(matches!(outcome, StopReason::Watchdog(_)));
        assert_eq!(outcome.exit_code(), EXIT_CODE_WATCHDOG);
        assert!(fb.state.lock().unwrap().gfxoff_enabled);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn proc_profiler_appearing_while_serving_causes_conflict_exit_3() {
        let (root, sock_path, proc_dir) = test_paths("proc_conflict");
        let fb = FakeBackend::new();
        let stop = Arc::new(AtomicBool::new(false));
        let cfg = base_config(sock_path.clone(), proc_dir.clone());

        let fb_srv = fb.clone();
        let handle = thread::spawn(move || run_serve_with_backend(cfg, fb_srv, stop));

        wait_for_socket(&sock_path);

        // Spawn a conflicting profiler entry in synthetic /proc before connecting.
        let prof_pid = proc_dir.join("4242");
        fs::create_dir_all(&prof_pid).unwrap();
        fs::write(prof_pid.join("comm"), "amdgpu_top\n").unwrap();

        let stream = UnixStream::connect(&sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let s: Sample = serde_json::from_str(&line).unwrap();
        assert_eq!(s.state, SampleState::Conflict);
        assert!(s.note.as_deref().unwrap_or("").contains("amdgpu_top"));

        let outcome = handle.join().unwrap().unwrap();
        assert!(matches!(outcome, StopReason::Conflict(_)));
        assert_eq!(outcome.exit_code(), EXIT_CODE_CONFLICT);
        assert!(fb.state.lock().unwrap().gfxoff_enabled);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_duplicate_active_listener_and_cleans_stale_socket() {
        let (root, sock_path, proc_dir) = test_paths("dup");
        fs::create_dir_all(sock_path.parent().unwrap()).unwrap();

        // Active listener -> second bind must refuse.
        let active = UnixListener::bind(&sock_path).unwrap();
        let err = SocketServer::bind(&sock_path, None, false).err().unwrap();
        assert!(err.contains("already listening"), "unexpected error: {err}");
        drop(active);

        // Stale socket left on disk after drop -> bind cleans it up and succeeds.
        assert!(sock_path.exists());
        let srv = SocketServer::bind(&sock_path, None, false).unwrap();
        drop(srv);
        assert!(!sock_path.exists());

        // Non-socket file at socket_path -> refused.
        fs::write(&sock_path, b"not a socket").unwrap();
        let err = SocketServer::bind(&sock_path, None, false).err().unwrap();
        assert!(err.contains("non-socket"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&proc_dir);
        let _ = fs::remove_dir_all(&root);
    }
}
