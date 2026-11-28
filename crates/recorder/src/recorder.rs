//! Headless recording driver over `observer_core::GpuObserver`.
//!
//! Holds the presence lock, keeps a viewer lease alive by polling `get_live`,
//! formats every frame with `observer_core`'s exact CSV header and row format,
//! and shuts down cleanly on duration expiry, SIGINT, or SIGTERM.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use observer_core::observer::{format_csv_header, format_csv_row};
use observer_core::{DayClock, GpuObserver, Millis, ObserverClock, ObserverFrame};

use crate::cli::{Config, RecordMode};
use crate::presence;
use crate::signals::interruptible_sleep;

/// Process exit codes.
pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_LOCK_HELD: i32 = 3;

/// Match `observer-core::CsvLogger` periodic flush cadence (10 rows = 1 s at 10 Hz).
const CSV_FLUSH_EVERY_ROWS: u64 = 10;
/// Match `crates/app` fdinfo scan cadence so active DRM clients wake `auto` mode.
const PROGRAMS_REFRESH_INTERVAL: Duration = Duration::from_millis(2_000);
/// Default poll interval: refreshes the 3 s viewer lease (6x margin) and stays well below
/// `MAX_FRAMES_PER_POLL` (20 frames = 2 s) while avoiding unnecessary `cvar` wakeups on idle ticks.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Default maximum wait for the worker thread to publish the discovered card.
pub const DEFAULT_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Why a recording stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    Duration,
    SigInt,
    SigTerm,
    CardDisappeared,
    WriteError(String),
}

impl StopReason {
    pub fn as_token(&self) -> &'static str {
        match self {
            StopReason::Duration => "duration",
            StopReason::SigInt => "sigint",
            StopReason::SigTerm => "sigterm",
            StopReason::CardDisappeared => "card_disappeared",
            StopReason::WriteError(_) => "write_error",
        }
    }

    pub fn is_clean(&self) -> bool {
        matches!(
            self,
            StopReason::Duration | StopReason::SigInt | StopReason::SigTerm
        )
    }
}

/// Failure before recording starts (or lock refusal).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordError {
    pub exit_code: i32,
    pub message: String,
}

impl RecordError {
    pub fn runtime(message: impl Into<String>) -> Self {
        RecordError {
            exit_code: EXIT_ERROR,
            message: message.into(),
        }
    }

    pub fn lock_held(message: impl Into<String>) -> Self {
        RecordError {
            exit_code: EXIT_LOCK_HELD,
            message: message.into(),
        }
    }
}

/// Final summary returned after a recording stops and flushes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordSummary {
    pub file: PathBuf,
    pub slot: String,
    pub mode: RecordMode,
    pub rows: u64,
    pub bytes: u64,
    pub reason: StopReason,
}

/// Injectable environment seams for `run_recording`.
pub struct RunEnv<'a> {
    pub lock_path: Option<&'a Path>,
    pub clock: &'a dyn ObserverClock,
    pub day_clock: &'a dyn DayClock,
    pub proc_root: Option<&'a Path>,
    pub poll_interval: Duration,
    pub discovery_timeout: Duration,
}

struct PidFileGuard {
    path: PathBuf,
}

impl PidFileGuard {
    fn create(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)?;
        writeln!(file, "{}", std::process::id())?;
        file.flush()?;
        Ok(PidFileGuard {
            path: path.to_path_buf(),
        })
    }
}

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct CsvFileWriter {
    writer: BufWriter<File>,
    rows: u64,
    bytes: u64,
    rows_since_flush: u64,
}

impl CsvFileWriter {
    fn create_new(path: &Path) -> Result<Self, RecordError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                RecordError::runtime(format!(
                    "could not create parent directory for {}: {e}",
                    path.display()
                ))
            })?;
        }
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    RecordError::runtime(format!("output file already exists: {}", path.display()))
                } else {
                    RecordError::runtime(format!("could not open CSV {}: {e}", path.display()))
                }
            })?;
        let header = format_csv_header();
        let header_len = header.len() as u64;
        let mut writer = BufWriter::new(file);
        if let Err(e) = writer
            .write_all(header.as_bytes())
            .and_then(|()| writer.flush())
        {
            drop(writer);
            let _ = fs::remove_file(path);
            return Err(RecordError::runtime(format!(
                "could not write CSV header to {}: {e}",
                path.display()
            )));
        }
        Ok(CsvFileWriter {
            writer,
            rows: 0,
            bytes: header_len,
            rows_since_flush: 0,
        })
    }

    fn write_frame(
        &mut self,
        frame: &ObserverFrame,
        started_at: Millis,
        day_clock: &dyn DayClock,
    ) -> io::Result<()> {
        let row = format_csv_row(frame, started_at, day_clock);
        let row_len = row.len() as u64;
        self.writer.write_all(row.as_bytes())?;
        self.rows = self.rows.saturating_add(1);
        self.bytes = self.bytes.saturating_add(row_len);
        self.rows_since_flush += 1;
        if self.rows_since_flush >= CSV_FLUSH_EVERY_ROWS {
            self.writer.flush()?;
            self.rows_since_flush = 0;
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<(u64, u64)> {
        self.writer.flush()?;
        Ok((self.rows, self.bytes))
    }
}

fn discover_card(
    observer: &GpuObserver,
    wanted_slot: Option<&str>,
    poll_step: Duration,
    timeout: Duration,
    check_stop: &dyn Fn() -> Option<StopReason>,
) -> Result<(String, Vec<ObserverFrame>), RecordError> {
    let deadline = Instant::now() + timeout;
    let step = poll_step.min(Duration::from_millis(100));
    loop {
        if check_stop().is_some() {
            return Err(RecordError::runtime("interrupted before recording started"));
        }
        let live = observer.get_live(None, Some(0), true);
        if let Some(slot) = live.slot
            && wanted_slot.is_none_or(|wanted| wanted == slot)
        {
            return Ok((slot, live.frames));
        }
        let now = Instant::now();
        if now >= deadline {
            let msg = match wanted_slot {
                Some(slot) => format!("GPU slot {slot} not found"),
                None => "no GPU card available to record".to_string(),
            };
            return Err(RecordError::runtime(msg));
        }
        let sleep = (deadline - now).min(step);
        interruptible_sleep(sleep);
    }
}

/// Runs a complete headless recording session.
///
/// The observer factory is only invoked after the presence lock is acquired
/// and the output path is verified not to exist, so a refused start never
/// wakes or touches a GPU.
pub fn run_recording<F>(
    config: &Config,
    env: &RunEnv<'_>,
    observer_factory: F,
    stdout: &mut dyn Write,
    check_stop: &dyn Fn() -> Option<StopReason>,
) -> Result<RecordSummary, RecordError>
where
    F: FnOnce() -> Result<GpuObserver, RecordError>,
{
    // 1. Presence lock first: refuse immediately with exit 3 if another observer/recorder holds it.
    let _presence_lock = match env.lock_path {
        Some(path) => match presence::acquire(path) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => {
                return Err(RecordError::lock_held(format!(
                    "another GPU observer or recorder holds {}",
                    path.display()
                )));
            }
            Err(e) => {
                return Err(RecordError::runtime(format!(
                    "could not acquire presence lock {}: {e}",
                    path.display()
                )));
            }
        },
        None => None,
    };

    // 2. Refuse existing output before waking the GPU (atomic O_EXCL still guards the open below).
    if fs::symlink_metadata(&config.out).is_ok() {
        return Err(RecordError::runtime(format!(
            "output file already exists: {}",
            config.out.display()
        )));
    }

    // 3. Start core observer, configure mode/slot, and verify the target card exists.
    let observer = observer_factory()?;
    observer.set_mode(config.mode.to_observer_mode(), config.slot.clone());
    let started_at = env.clock.now_ms();

    let (resolved_slot, initial_frames) = match discover_card(
        &observer,
        config.slot.as_deref(),
        env.poll_interval,
        env.discovery_timeout,
        check_stop,
    ) {
        Ok(found) => found,
        Err(err) => {
            observer.shutdown();
            return Err(err);
        }
    };

    // 4. Create the CSV file atomically and write the exact core header.
    let mut csv = match CsvFileWriter::create_new(&config.out) {
        Ok(writer) => writer,
        Err(err) => {
            observer.shutdown();
            return Err(err);
        }
    };

    // 5. Write optional PID file (removed automatically when dropped).
    let pid_guard = match &config.pid_file {
        Some(path) => match PidFileGuard::create(path) {
            Ok(guard) => Some(guard),
            Err(e) => {
                drop(csv);
                let _ = fs::remove_file(&config.out);
                observer.shutdown();
                return Err(RecordError::runtime(format!(
                    "could not write pid file {}: {e}",
                    path.display()
                )));
            }
        },
        None => None,
    };

    // 6. Announce recording start for calling scripts.
    let _ = writeln!(
        stdout,
        "RECORDING file={} slot={} mode={}",
        config.out.display(),
        resolved_slot,
        config.mode.as_str()
    );
    let _ = stdout.flush();

    let deadline = config.duration.map(|d| Instant::now() + d);
    let mut last_seq = 0u64;
    let mut stop_reason: Option<StopReason> = None;

    for frame in &initial_frames {
        if frame.seq <= last_seq {
            continue;
        }
        if let Err(e) = csv.write_frame(frame, started_at, env.day_clock) {
            stop_reason = Some(StopReason::WriteError(e.to_string()));
            break;
        }
        last_seq = frame.seq;
    }

    // 7. Refresh the viewer lease and drain frames until duration expiry, signal, or error.
    // Sleep before the next `get_live` because `discover_card` just refreshed the lease and drained.
    let mut last_programs_scan: Option<Instant> = None;
    let stop_reason = match stop_reason {
        Some(reason) => reason,
        None => loop {
            if let Some(reason) = check_stop() {
                break reason;
            }
            let sleep = match deadline {
                Some(d) => d
                    .saturating_duration_since(Instant::now())
                    .min(env.poll_interval),
                None => env.poll_interval,
            };
            if sleep.is_zero() {
                break StopReason::Duration;
            }
            interruptible_sleep(sleep);

            if let Some(reason) = check_stop() {
                break reason;
            }
            let now = Instant::now();
            if deadline.is_some_and(|d| now >= d) {
                break StopReason::Duration;
            }

            if let Some(proc_root) = env.proc_root {
                let due = last_programs_scan.is_none_or(|prev| {
                    now.saturating_duration_since(prev) >= PROGRAMS_REFRESH_INTERVAL
                });
                if due {
                    last_programs_scan = Some(now);
                    if observer.list_programs_from(proc_root).is_err() {
                        observer.update_fdinfo_activity(std::collections::HashSet::new());
                    }
                }
            }

            let live = observer.get_live(None, Some(last_seq), true);
            let mut write_err = None;
            for frame in &live.frames {
                if frame.seq <= last_seq {
                    continue;
                }
                if let Err(e) = csv.write_frame(frame, started_at, env.day_clock) {
                    write_err = Some(e.to_string());
                    break;
                }
                last_seq = frame.seq;
            }
            if let Some(err) = write_err {
                break StopReason::WriteError(err);
            }
            if live.slot.is_none() {
                break StopReason::CardDisappeared;
            }
        },
    };

    // 8. Final drain of any frames buffered before shutdown, then flush, close, and stop worker.
    let mut final_reason = stop_reason;
    if !matches!(final_reason, StopReason::WriteError(_)) {
        let live = observer.get_live(None, Some(last_seq), true);
        for frame in &live.frames {
            if frame.seq <= last_seq {
                continue;
            }
            if let Err(e) = csv.write_frame(frame, started_at, env.day_clock) {
                final_reason = StopReason::WriteError(e.to_string());
                break;
            }
            last_seq = frame.seq;
        }
    }

    let (rows, bytes) = match csv.finish() {
        Ok(counts) => counts,
        Err(e) => {
            if !matches!(final_reason, StopReason::WriteError(_)) {
                final_reason = StopReason::WriteError(e.to_string());
            }
            (0, 0)
        }
    };

    observer.shutdown();
    drop(pid_guard);

    let _ = writeln!(
        stdout,
        "STOPPED rows={rows} bytes={bytes} reason={}",
        final_reason.as_token()
    );
    let _ = stdout.flush();

    Ok(RecordSummary {
        file: config.out.clone(),
        slot: resolved_slot,
        mode: config.mode,
        rows,
        bytes,
        reason: final_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use observer_core::clock::fixed_offset;
    use observer_core::{
        BoardTelemetry, CSV_COLUMNS, CardInfo, ChipLayout, CsvLogger, DiscoveryResult, Gfx12Target,
        MmrBackend, MmrError, RawGfx12Sample, SysfsBackend, SystemObserverClock,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    const TEST_SLOT: &str = "0000:03:00.0";

    fn scratch_dir(label: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("home-server-dashboard-scratch")
            .join("gpu-observer")
            .join("recorder")
            .join(format!("test-{label}-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct FakeSysfs {
        cards: Vec<CardInfo>,
        busy_pct: u32,
    }

    impl FakeSysfs {
        fn gfx12(busy_pct: u32) -> Self {
            FakeSysfs {
                cards: vec![CardInfo {
                    slot: TEST_SLOT.to_string(),
                    card: "card1".to_string(),
                    model: "Radeon RX 9070 XT".to_string(),
                    integrated: false,
                    device_dir: PathBuf::from("/fake/card1/device"),
                    discovery: DiscoveryResult::Supported(Gfx12Target {
                        gc_version: "12.0.1".to_string(),
                        gc_base: 0x1260,
                        sdma0_base: Some(0x1260),
                        sdma1_base: Some(0x1260),
                        render_node: "renderD128".to_string(),
                    }),
                }],
                busy_pct,
            }
        }

        fn empty() -> Self {
            FakeSysfs {
                cards: Vec::new(),
                busy_pct: 0,
            }
        }
    }

    impl SysfsBackend for FakeSysfs {
        fn discover_cards(&self) -> Vec<CardInfo> {
            self.cards.clone()
        }

        fn read_telemetry(&self, _card: &CardInfo) -> (BoardTelemetry, Option<u32>) {
            (
                BoardTelemetry {
                    gpu_busy_percent: Some(self.busy_pct),
                    umc_busy_percent: Some(self.busy_pct / 2),
                    gfxclk_mhz: Some(2750),
                    uclk_mhz: Some(1250),
                    reported_power_w: Some(240),
                    temp_edge_c: Some(58),
                    temp_hotspot_c: Some(79),
                    vram_used_bytes: Some(2 * 1024 * 1024 * 1024),
                    vram_total_bytes: Some(16 * 1024 * 1024 * 1024),
                    ..Default::default()
                },
                Some(self.busy_pct / 2),
            )
        }

        fn has_active_kfd_client(&self) -> bool {
            false
        }
    }

    #[derive(Clone, Default)]
    struct FakeMmrCounters {
        opens: Arc<AtomicUsize>,
        closes: Arc<AtomicUsize>,
        is_open: Arc<AtomicBool>,
    }

    struct FakeMmr {
        counters: FakeMmrCounters,
    }

    impl FakeMmr {
        fn new() -> (Self, FakeMmrCounters) {
            let counters = FakeMmrCounters::default();
            (
                FakeMmr {
                    counters: counters.clone(),
                },
                counters,
            )
        }
    }

    impl MmrBackend for FakeMmr {
        fn open(&mut self, _target: &Gfx12Target) -> Result<(), MmrError> {
            self.counters.opens.fetch_add(1, Ordering::SeqCst);
            self.counters.is_open.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn read_sample(&mut self) -> Result<RawGfx12Sample, MmrError> {
            Ok(RawGfx12Sample {
                grbm_status: (1 << 31) | (1 << 22),
                grbm_status2: 1 << 30,
                grbm_status_se: [1 << 27; 4],
                cp_cpc_busy_stat: 0,
                sdma0_status: Some(1),
                sdma1_status: Some(1),
            })
        }

        fn read_dev_info(&mut self) -> Result<ChipLayout, MmrError> {
            Ok(ChipLayout {
                num_shader_engines: 4,
                num_shader_arrays_per_engine: 2,
                cu_active_number: 64,
                num_rb_pipes: 16,
                gl2c_cache_size: 8 * 1024 * 1024,
                mall_size: 64 * 1024 * 1024,
            })
        }

        fn close(&mut self) {
            if self.counters.is_open.swap(false, Ordering::SeqCst) {
                self.counters.closes.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn is_open(&self) -> bool {
            self.counters.is_open.load(Ordering::SeqCst)
        }
    }

    fn spawn_fake_observer(
        sysfs: FakeSysfs,
        mmr: FakeMmr,
        unused_dir: PathBuf,
    ) -> Result<GpuObserver, RecordError> {
        let clock = Arc::new(SystemObserverClock);
        let logger = CsvLogger::with_caps_and_clock(
            unused_dir,
            10 * 1024 * 1024,
            50 * 1024 * 1024,
            Box::new(fixed_offset(0)),
        );
        GpuObserver::spawn_with_backends(Box::new(sysfs), Box::new(mmr), clock, logger, 20)
            .map_err(|e| RecordError::runtime(format!("spawn failed: {e}")))
    }

    #[test]
    fn presence_lock_refusal_exits_3_without_creating_output_or_waking_gpu() {
        let dir = scratch_dir("lock-refused");
        let lock_path = dir.join(presence::LOCK_FILE_NAME);
        let out_path = dir.join("out.csv");
        let _held = presence::acquire(&lock_path).unwrap().unwrap();

        let factory_called = AtomicBool::new(false);
        let config = Config {
            out: out_path.clone(),
            duration: Some(Duration::from_millis(200)),
            mode: RecordMode::Auto,
            slot: None,
            pid_file: Some(dir.join("rec.pid")),
        };
        let clock = SystemObserverClock;
        let day_clock = fixed_offset(0);
        let env = RunEnv {
            lock_path: Some(&lock_path),
            clock: &clock,
            day_clock: &day_clock,
            proc_root: None,
            poll_interval: Duration::from_millis(20),
            discovery_timeout: Duration::from_millis(500),
        };
        let mut out_buf = Vec::new();
        let err = run_recording(
            &config,
            &env,
            || {
                factory_called.store(true, Ordering::SeqCst);
                let (mmr, _) = FakeMmr::new();
                spawn_fake_observer(FakeSysfs::gfx12(50), mmr, dir.join("unused"))
            },
            &mut out_buf,
            &|| None,
        )
        .unwrap_err();

        assert_eq!(err.exit_code, EXIT_LOCK_HELD);
        assert!(!factory_called.load(Ordering::SeqCst));
        assert!(!out_path.exists());
        assert!(!dir.join("rec.pid").exists());
        assert!(out_buf.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_existing_output_file_without_overwriting() {
        let dir = scratch_dir("file-exists");
        let lock_path = dir.join(presence::LOCK_FILE_NAME);
        let out_path = dir.join("existing.csv");
        fs::write(&out_path, "keep me\n").unwrap();

        let config = Config {
            out: out_path.clone(),
            duration: Some(Duration::from_millis(200)),
            mode: RecordMode::Auto,
            slot: None,
            pid_file: None,
        };
        let clock = SystemObserverClock;
        let day_clock = fixed_offset(0);
        let env = RunEnv {
            lock_path: Some(&lock_path),
            clock: &clock,
            day_clock: &day_clock,
            proc_root: None,
            poll_interval: Duration::from_millis(20),
            discovery_timeout: Duration::from_millis(500),
        };
        let mut out_buf = Vec::new();
        let err = run_recording(
            &config,
            &env,
            || {
                let (mmr, _) = FakeMmr::new();
                spawn_fake_observer(FakeSysfs::gfx12(50), mmr, dir.join("unused"))
            },
            &mut out_buf,
            &|| None,
        )
        .unwrap_err();

        assert_eq!(err.exit_code, EXIT_ERROR);
        assert!(err.message.contains("already exists"));
        assert_eq!(fs::read_to_string(&out_path).unwrap(), "keep me\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fails_cleanly_when_no_card_exists() {
        let dir = scratch_dir("no-card");
        let lock_path = dir.join(presence::LOCK_FILE_NAME);
        let out_path = dir.join("out.csv");

        let config = Config {
            out: out_path.clone(),
            duration: Some(Duration::from_millis(200)),
            mode: RecordMode::Auto,
            slot: None,
            pid_file: None,
        };
        let clock = SystemObserverClock;
        let day_clock = fixed_offset(0);
        let env = RunEnv {
            lock_path: Some(&lock_path),
            clock: &clock,
            day_clock: &day_clock,
            proc_root: None,
            poll_interval: Duration::from_millis(20),
            discovery_timeout: Duration::from_millis(120),
        };
        let mut out_buf = Vec::new();
        let err = run_recording(
            &config,
            &env,
            || {
                let (mmr, _) = FakeMmr::new();
                spawn_fake_observer(FakeSysfs::empty(), mmr, dir.join("unused"))
            },
            &mut out_buf,
            &|| None,
        )
        .unwrap_err();

        assert_eq!(err.exit_code, EXIT_ERROR);
        assert!(err.message.contains("no GPU card"));
        assert!(!out_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duration_stop_writes_expected_csv_header_rows_and_status_lines() {
        let dir = scratch_dir("duration-csv");
        let lock_path = dir.join(presence::LOCK_FILE_NAME);
        let out_path = dir.join("run.csv");
        let pid_path = dir.join("rec.pid");
        let (mmr, counters) = FakeMmr::new();
        let mut mmr_opt = Some(mmr);

        let config = Config {
            out: out_path.clone(),
            duration: Some(Duration::from_millis(350)),
            mode: RecordMode::ForceOn,
            slot: Some(TEST_SLOT.to_string()),
            pid_file: Some(pid_path.clone()),
        };
        let clock = SystemObserverClock;
        let day_clock = fixed_offset(0);
        let env = RunEnv {
            lock_path: Some(&lock_path),
            clock: &clock,
            day_clock: &day_clock,
            proc_root: None,
            poll_interval: Duration::from_millis(30),
            discovery_timeout: Duration::from_millis(1_000),
        };
        let mut out_buf = Vec::new();
        let out_buf_ref = &mut out_buf;
        let saw_pid = AtomicBool::new(false);
        let pid_check = pid_path.clone();
        let summary = run_recording(
            &config,
            &env,
            || {
                spawn_fake_observer(
                    FakeSysfs::gfx12(75),
                    mmr_opt.take().unwrap(),
                    dir.join("unused"),
                )
            },
            out_buf_ref,
            &|| {
                if let Ok(text) = fs::read_to_string(&pid_check)
                    && text.trim() == std::process::id().to_string()
                {
                    saw_pid.store(true, Ordering::SeqCst);
                }
                None
            },
        )
        .unwrap();

        assert!(
            saw_pid.load(Ordering::SeqCst),
            "pid file must hold recorder PID while running"
        );

        assert_eq!(summary.reason, StopReason::Duration);
        assert_eq!(summary.slot, TEST_SLOT);
        assert_eq!(summary.mode, RecordMode::ForceOn);
        assert!(
            summary.rows >= 2,
            "expected >= 2 rows, got {}",
            summary.rows
        );
        assert!(
            !counters.is_open.load(Ordering::SeqCst),
            "render node must close on stop"
        );
        assert!(counters.opens.load(Ordering::SeqCst) >= 1);
        assert!(!pid_path.exists(), "pid file must be removed on clean exit");
        // Presence lock must be released so another holder can immediately acquire it.
        assert!(presence::acquire(&lock_path).unwrap().is_some());

        let stdout_text = String::from_utf8(out_buf).unwrap();
        let out_lines: Vec<&str> = stdout_text.lines().collect();
        assert_eq!(out_lines.len(), 2);
        assert_eq!(
            out_lines[0],
            format!(
                "RECORDING file={} slot={TEST_SLOT} mode=force-on",
                out_path.display()
            )
        );
        assert_eq!(
            out_lines[1],
            format!(
                "STOPPED rows={} bytes={} reason=duration",
                summary.rows, summary.bytes
            )
        );

        let csv_text = fs::read_to_string(&out_path).unwrap();
        assert_eq!(csv_text.len() as u64, summary.bytes);
        assert!(csv_text.ends_with('\n'));
        let csv_lines: Vec<&str> = csv_text.lines().collect();
        assert_eq!(csv_lines.len() as u64, summary.rows + 1);
        assert_eq!(csv_lines[0], CSV_COLUMNS.join(","));

        let first_row: Vec<&str> = csv_lines[1].split(',').collect();
        assert_eq!(first_row.len(), CSV_COLUMNS.len());
        assert_eq!(first_row[3], "active");
        assert_eq!(first_row[4], "50");
        assert_eq!(first_row[5], "100.0"); // gui_pct
        let gpu_busy_idx = CSV_COLUMNS
            .iter()
            .position(|&c| c == "gpu_busy_pct")
            .unwrap();
        assert_eq!(first_row[gpu_busy_idx], "75");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stops_cleanly_with_signal_reason() {
        let dir = scratch_dir("signal-stop");
        let lock_path = dir.join(presence::LOCK_FILE_NAME);
        let out_path = dir.join("sig.csv");
        let (mmr, counters) = FakeMmr::new();
        let mut mmr_opt = Some(mmr);
        let polls = AtomicUsize::new(0);

        let config = Config {
            out: out_path.clone(),
            duration: None,
            mode: RecordMode::Auto,
            slot: None,
            pid_file: None,
        };
        let clock = SystemObserverClock;
        let day_clock = fixed_offset(0);
        let env = RunEnv {
            lock_path: Some(&lock_path),
            clock: &clock,
            day_clock: &day_clock,
            proc_root: None,
            poll_interval: Duration::from_millis(20),
            discovery_timeout: Duration::from_millis(1_000),
        };
        let mut out_buf = Vec::new();
        let summary = run_recording(
            &config,
            &env,
            || {
                spawn_fake_observer(
                    FakeSysfs::gfx12(0),
                    mmr_opt.take().unwrap(),
                    dir.join("unused"),
                )
            },
            &mut out_buf,
            &|| {
                if polls.fetch_add(1, Ordering::SeqCst) >= 4 {
                    Some(StopReason::SigTerm)
                } else {
                    None
                }
            },
        )
        .unwrap();

        assert_eq!(summary.reason, StopReason::SigTerm);
        assert!(summary.rows >= 1);
        // Idle card in Auto mode must never open the render node.
        assert_eq!(counters.opens.load(Ordering::SeqCst), 0);
        let stdout_text = String::from_utf8(out_buf).unwrap();
        assert!(stdout_text.contains("reason=sigterm"));

        let csv_text = fs::read_to_string(&out_path).unwrap();
        let csv_lines: Vec<&str> = csv_text.lines().collect();
        let first_row: Vec<&str> = csv_lines[1].split(',').collect();
        assert_eq!(first_row.len(), CSV_COLUMNS.len());
        assert_eq!(first_row[3], "idle_gated");
        assert_eq!(first_row[5], ""); // gui_pct empty while idle_gated

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_refused_when_output_path_cannot_be_created() {
        let dir = scratch_dir("log-refused");
        let lock_path = dir.join(presence::LOCK_FILE_NAME);
        let blocker = dir.join("not-a-dir");
        fs::write(&blocker, "file").unwrap();
        let out_path = blocker.join("run.csv");

        let config = Config {
            out: out_path,
            duration: Some(Duration::from_millis(200)),
            mode: RecordMode::Auto,
            slot: None,
            pid_file: None,
        };
        let clock = SystemObserverClock;
        let day_clock = fixed_offset(0);
        let env = RunEnv {
            lock_path: Some(&lock_path),
            clock: &clock,
            day_clock: &day_clock,
            proc_root: None,
            poll_interval: Duration::from_millis(20),
            discovery_timeout: Duration::from_millis(500),
        };
        let mut out_buf = Vec::new();
        let err = run_recording(
            &config,
            &env,
            || {
                let (mmr, _) = FakeMmr::new();
                spawn_fake_observer(FakeSysfs::gfx12(20), mmr, dir.join("unused"))
            },
            &mut out_buf,
            &|| None,
        )
        .unwrap_err();

        assert_eq!(err.exit_code, EXIT_ERROR);
        assert!(out_buf.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
