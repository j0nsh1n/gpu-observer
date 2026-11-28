//! Non-root client for the optional `gpu-counters` root service (`PROTOCOL.md` v1).
//!
//! Connects to `/run/gpu-counters/gpu-counters.sock` (or `$GPU_OBSERVER_COUNTERS_SOCK`
//! when set for testing) if present and readable, reconnects every few seconds when
//! absent, and never fails when the service is not running. Read-only on the socket:
//! never writes bytes back to the server.

use std::io::{self, BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use observer_core::{BoardTelemetry, CounterCsvValues, Millis, ObserverClock, is_valid_slot};
use serde::{Deserialize, Serialize};

/// Default Unix domain socket streamed by the root `gpu-counters` helper.
pub const DEFAULT_SOCKET_PATH: &str = "/run/gpu-counters/gpu-counters.sock";
/// Optional override env var (used when testing against a fake socket server).
pub const SOCKET_ENV_VAR: &str = "GPU_OBSERVER_COUNTERS_SOCK";
/// Supported protocol version (`PROTOCOL.md`).
pub const PROTOCOL_VERSION: u32 = 1;
/// Delay between reconnect attempts when the socket is absent or closed.
pub const RECONNECT_INTERVAL_MS: u64 = 2_000;
/// Read timeout so the reader thread observes shutdown promptly on quiet sockets.
const READ_TIMEOUT_MS: u64 = 500;
/// Sleep granularity during reconnect backoff so shutdown joins promptly.
const RECONNECT_STEP_MS: u64 = 100;
/// Upper bound on a single NDJSON line from the socket.
pub const MAX_LINE_BYTES: usize = 8 * 1024;
/// Minimum L2->fabric traffic (GB/s) required before estimating Infinity Cache hit share.
pub const MIN_L2_OUT_GBPS: f64 = 5.0;
/// Theoretical GDDR6 peak GB/s per MHz of UCLK on 256-bit 16-transfer/uclk (`0.512 * uclk`).
pub const UCLK_TO_PEAK_GBPS: f64 = 0.512;

/// Resolves the counter socket path from `$GPU_OBSERVER_COUNTERS_SOCK` or the default path.
pub fn resolve_socket_path() -> PathBuf {
    std::env::var_os(SOCKET_ENV_VAR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH))
}

/// Service state values defined by `PROTOCOL.md` v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CounterServiceState {
    Starting,
    Counting,
    Conflict,
    Stopped,
}

/// One newline-delimited JSON sample sent by `gpu-counters`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WireSample {
    pub v: u32,
    pub t_ms: u64,
    pub window_ms: u32,
    pub slot: String,
    pub state: CounterServiceState,
    #[serde(default)]
    pub l2_fabric_rd_bytes: Option<u64>,
    #[serde(default)]
    pub l2_fabric_wr_bytes: Option<u64>,
    #[serde(default)]
    pub pcie_shader_rd_bytes: Option<u64>,
    #[serde(default)]
    pub pcie_shader_wr_bytes: Option<u64>,
    #[serde(default)]
    pub multiplexed: bool,
    #[serde(default)]
    pub note: Option<String>,
}

/// Errors returned by [`parse_protocol_line`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    Json(String),
    UnsupportedVersion(u32),
    InvalidSlot(String),
}

/// Parses and validates one `PROTOCOL.md` v1 NDJSON line.
pub fn parse_protocol_line(line: &str) -> Result<WireSample, ParseError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(ParseError::Empty);
    }
    let sample: WireSample =
        serde_json::from_str(trimmed).map_err(|err| ParseError::Json(err.to_string()))?;
    if sample.v != PROTOCOL_VERSION {
        return Err(ParseError::UnsupportedVersion(sample.v));
    }
    if !is_valid_slot(&sample.slot) {
        return Err(ParseError::InvalidSlot(sample.slot));
    }
    Ok(sample)
}

/// Held read/write rate pair for either L2->fabric or PCIe shader traffic.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RatePair {
    pub rd_bytes_per_s: f64,
    pub wr_bytes_per_s: f64,
    pub rd_gbps: f64,
    pub wr_gbps: f64,
    pub updated_at_ms: Millis,
}

impl RatePair {
    fn from_window(rd_bytes: u64, wr_bytes: u64, window_ms: u32, updated_at_ms: Millis) -> Self {
        let dt_s = f64::from(window_ms) / 1000.0;
        let rd_bytes_per_s = rd_bytes as f64 / dt_s;
        let wr_bytes_per_s = wr_bytes as f64 / dt_s;
        RatePair {
            rd_bytes_per_s,
            wr_bytes_per_s,
            rd_gbps: rd_bytes_per_s / 1e9,
            wr_gbps: wr_bytes_per_s / 1e9,
            updated_at_ms,
        }
    }
}

/// Status of the derived Infinity Cache hit-share estimate (`FINDINGS.md` section 2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IcEstimateStatus {
    /// `L2out >= 5 GB/s` and both UMC activity and UCLK are present.
    Estimate,
    /// `L2out < 5 GB/s`; too noisy to estimate hit share.
    TooLittleTraffic,
    /// `gpu_metrics` UMC busy % or UCLK is missing or zero.
    NoTelemetry,
}

/// Derived Infinity Cache (MALL) estimate — always an estimate, never a hardware hit counter.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IcEstimate {
    pub status: IcEstimateStatus,
    /// Estimated hit share in `0.0..=100.0` (only `Some` when `status == Estimate`).
    pub hit_est_pct: Option<f64>,
    /// Guaranteed lower bound in `0.0..=100.0`: `max(0, 1 - peak(uclk)/L2out) * 100`.
    pub lower_bound_pct: Option<f64>,
    pub l2_out_gbps: f64,
    pub l2_rd_gbps: f64,
    pub l2_wr_gbps: f64,
    pub dram_est_gbps: Option<f64>,
    pub peak_dram_gbps: Option<f64>,
}

/// Computes the Infinity Cache hit-share estimate and strict lower bound from
/// `L2out` GB/s and `gpu_metrics` `average_umc_activity` + `current_uclk`.
pub fn estimate_infinity_cache(
    l2_rd_gbps: f64,
    l2_wr_gbps: f64,
    umc_busy_percent: Option<u32>,
    uclk_mhz: Option<u16>,
) -> IcEstimate {
    let l2_rd_gbps = if l2_rd_gbps.is_finite() {
        l2_rd_gbps.max(0.0)
    } else {
        0.0
    };
    let l2_wr_gbps = if l2_wr_gbps.is_finite() {
        l2_wr_gbps.max(0.0)
    } else {
        0.0
    };
    let l2_out_gbps = l2_rd_gbps + l2_wr_gbps;
    let peak_dram_gbps = uclk_mhz
        .filter(|&u| u > 0)
        .map(|u| UCLK_TO_PEAK_GBPS * f64::from(u));
    let dram_est_gbps = match (umc_busy_percent, peak_dram_gbps) {
        (Some(umc), Some(peak)) => Some((f64::from(umc) / 100.0) * peak),
        _ => None,
    };
    let lower_bound_pct = peak_dram_gbps.map(|peak| {
        if l2_out_gbps > 0.0 {
            (1.0 - peak / l2_out_gbps).max(0.0) * 100.0
        } else {
            0.0
        }
    });

    if l2_out_gbps < MIN_L2_OUT_GBPS {
        return IcEstimate {
            status: IcEstimateStatus::TooLittleTraffic,
            hit_est_pct: None,
            lower_bound_pct,
            l2_out_gbps,
            l2_rd_gbps,
            l2_wr_gbps,
            dram_est_gbps,
            peak_dram_gbps,
        };
    }

    match dram_est_gbps {
        Some(dram_est) => {
            let hit_frac = (1.0 - dram_est / l2_out_gbps).clamp(0.0, 1.0);
            IcEstimate {
                status: IcEstimateStatus::Estimate,
                hit_est_pct: Some(hit_frac * 100.0),
                lower_bound_pct,
                l2_out_gbps,
                l2_rd_gbps,
                l2_wr_gbps,
                dram_est_gbps: Some(dram_est),
                peak_dram_gbps,
            }
        }
        None => IcEstimate {
            status: IcEstimateStatus::NoTelemetry,
            hit_est_pct: None,
            lower_bound_pct,
            l2_out_gbps,
            l2_rd_gbps,
            l2_wr_gbps,
            dram_est_gbps: None,
            peak_dram_gbps,
        },
    }
}

/// Optional `counters` object exposed on `observer_live`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CountersPayload {
    pub state: CounterServiceState,
    pub slot: String,
    pub multiplexed: bool,
    pub age_ms: u64,
    pub note: Option<String>,
    pub l2_fabric_rd_gbps: Option<f64>,
    pub l2_fabric_wr_gbps: Option<f64>,
    pub l2_fabric_age_ms: Option<u64>,
    pub pcie_shader_rd_gbps: Option<f64>,
    pub pcie_shader_wr_gbps: Option<f64>,
    pub pcie_shader_age_ms: Option<u64>,
    pub ic_estimate: Option<IcEstimate>,
}

/// Pure, clock-injected multiplex holder for `PROTOCOL.md` v1 samples.
#[derive(Debug, Default)]
pub struct CounterTracker {
    connected: bool,
    slot: Option<String>,
    state: Option<CounterServiceState>,
    multiplexed: bool,
    note: Option<String>,
    last_sample_ms: Option<Millis>,
    l2_fabric: Option<RatePair>,
    pcie_shader: Option<RatePair>,
}

impl CounterTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_connect(&mut self) {
        self.clear_samples();
        self.connected = true;
    }

    pub fn on_disconnect(&mut self) {
        self.clear_samples();
        self.connected = false;
    }

    pub fn is_connected(&self) -> bool {
        self.connected && self.state != Some(CounterServiceState::Stopped)
    }

    fn clear_samples(&mut self) {
        self.slot = None;
        self.state = None;
        self.multiplexed = false;
        self.note = None;
        self.last_sample_ms = None;
        self.l2_fabric = None;
        self.pcie_shader = None;
    }

    /// Ingests one validated `PROTOCOL.md` v1 sample, holding the last value per
    /// multiplexed pair across alternating windows.
    pub fn ingest(&mut self, sample: WireSample, recv_ms: Millis) {
        if self.slot.as_deref() != Some(sample.slot.as_str()) {
            self.l2_fabric = None;
            self.pcie_shader = None;
        }
        self.connected = true;
        self.slot = Some(sample.slot);
        self.state = Some(sample.state);
        self.multiplexed = sample.multiplexed;
        self.note = sample.note;
        self.last_sample_ms = Some(recv_ms);

        match sample.state {
            CounterServiceState::Stopped | CounterServiceState::Conflict => {
                self.l2_fabric = None;
                self.pcie_shader = None;
            }
            CounterServiceState::Starting => {}
            CounterServiceState::Counting => {
                if sample.window_ms == 0 {
                    return;
                }
                if let (Some(rd), Some(wr)) = (sample.l2_fabric_rd_bytes, sample.l2_fabric_wr_bytes)
                {
                    self.l2_fabric = Some(RatePair::from_window(rd, wr, sample.window_ms, recv_ms));
                }
                if let (Some(rd), Some(wr)) =
                    (sample.pcie_shader_rd_bytes, sample.pcie_shader_wr_bytes)
                {
                    self.pcie_shader =
                        Some(RatePair::from_window(rd, wr, sample.window_ms, recv_ms));
                }
            }
        }
    }

    /// Builds the optional `counters` payload for `observer_live`, pairing held L2
    /// rates with the frame's `gpu_metrics` telemetry. Returns `None` when the
    /// service is absent, stopped, or streaming a different PCI slot.
    pub fn snapshot(
        &self,
        active_slot: Option<&str>,
        telemetry: Option<&BoardTelemetry>,
        now_ms: Millis,
    ) -> Option<CountersPayload> {
        if !self.connected {
            return None;
        }
        let state = self.state?;
        if state == CounterServiceState::Stopped {
            return None;
        }
        let slot = self.slot.as_ref()?;
        if let Some(wanted) = active_slot
            && wanted != slot.as_str()
        {
            return None;
        }
        let last_ms = self.last_sample_ms?;
        let age_ms = now_ms.saturating_sub(last_ms);

        let ic_estimate = if state == CounterServiceState::Counting {
            self.l2_fabric.map(|pair| {
                let umc = telemetry.and_then(|t| t.umc_busy_percent);
                let uclk = telemetry.and_then(|t| t.uclk_mhz);
                estimate_infinity_cache(pair.rd_gbps, pair.wr_gbps, umc, uclk)
            })
        } else {
            None
        };

        Some(CountersPayload {
            state,
            slot: slot.clone(),
            multiplexed: self.multiplexed,
            age_ms,
            note: self.note.clone(),
            l2_fabric_rd_gbps: self.l2_fabric.map(|p| p.rd_gbps),
            l2_fabric_wr_gbps: self.l2_fabric.map(|p| p.wr_gbps),
            l2_fabric_age_ms: self
                .l2_fabric
                .map(|p| now_ms.saturating_sub(p.updated_at_ms)),
            pcie_shader_rd_gbps: self.pcie_shader.map(|p| p.rd_gbps),
            pcie_shader_wr_gbps: self.pcie_shader.map(|p| p.wr_gbps),
            pcie_shader_age_ms: self
                .pcie_shader
                .map(|p| now_ms.saturating_sub(p.updated_at_ms)),
            ic_estimate,
        })
    }

    /// Computes trailing CSV counter columns for one recorded frame (`None` when absent).
    pub fn csv_values(
        &self,
        slot: &str,
        telemetry: &BoardTelemetry,
        now_ms: Millis,
    ) -> Option<CounterCsvValues> {
        let snap = self.snapshot(Some(slot), Some(telemetry), now_ms)?;
        if snap.state != CounterServiceState::Counting {
            return None;
        }
        let (ic_hit_est_pct, ic_hit_lower_bound_pct) = match snap.ic_estimate {
            Some(ic) if ic.status == IcEstimateStatus::Estimate => {
                (ic.hit_est_pct, ic.lower_bound_pct)
            }
            _ => (None, None),
        };
        let values = CounterCsvValues {
            ic_hit_est_pct,
            ic_hit_lower_bound_pct,
            pcie_shader_rd_gbps: snap.pcie_shader_rd_gbps,
            pcie_shader_wr_gbps: snap.pcie_shader_wr_gbps,
        };
        if values.ic_hit_est_pct.is_none()
            && values.ic_hit_lower_bound_pct.is_none()
            && values.pcie_shader_rd_gbps.is_none()
            && values.pcie_shader_wr_gbps.is_none()
        {
            None
        } else {
            Some(values)
        }
    }
}

/// Reads at most `limit` bytes up to `\n`, discarding the tail of any overlong line.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> io::Result<Option<String>> {
    buf.clear();
    let mut overflowed = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() && !overflowed {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..pos];
            if !overflowed && buf.len() + chunk.len() <= limit {
                buf.extend_from_slice(chunk);
            } else {
                overflowed = true;
            }
            reader.consume(pos + 1);
            break;
        }
        let len = available.len();
        if !overflowed && buf.len() + len <= limit {
            buf.extend_from_slice(available);
        } else {
            overflowed = true;
        }
        reader.consume(len);
    }
    if overflowed {
        return Ok(Some(String::new()));
    }
    Ok(Some(String::from_utf8_lossy(buf).into_owned()))
}

/// Background Unix-socket reader for `gpu-counters`.
pub struct CountersClient {
    tracker: Arc<Mutex<CounterTracker>>,
    clock: Arc<dyn ObserverClock>,
    shutdown: Arc<AtomicBool>,
    reconnect_now: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl CountersClient {
    /// Spawns the background socket-reader thread targeting `socket_path`.
    /// Never fails if `socket_path` does not exist.
    pub fn spawn(socket_path: PathBuf, clock: Arc<dyn ObserverClock>) -> io::Result<Self> {
        let tracker = Arc::new(Mutex::new(CounterTracker::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let reconnect_now = Arc::new(AtomicBool::new(false));
        let worker_tracker = Arc::clone(&tracker);
        let worker_clock = Arc::clone(&clock);
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_reconnect = Arc::clone(&reconnect_now);
        let handle = thread::Builder::new()
            .name("gpu-counters-client".to_string())
            .spawn(move || {
                socket_reader_loop(
                    socket_path,
                    worker_tracker,
                    worker_clock,
                    worker_shutdown,
                    worker_reconnect,
                )
            })?;
        Ok(CountersClient {
            tracker,
            clock,
            shutdown,
            reconnect_now,
            worker: Mutex::new(Some(handle)),
        })
    }

    /// Creates a client with no background thread for deterministic unit tests.
    #[cfg(test)]
    pub fn detached(clock: Arc<dyn ObserverClock>) -> Self {
        CountersClient {
            tracker: Arc::new(Mutex::new(CounterTracker::new())),
            clock,
            shutdown: Arc::new(AtomicBool::new(false)),
            reconnect_now: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
        }
    }

    /// Returns `true` when connected to a live (non-stopped) counter service stream.
    pub fn is_connected(&self) -> bool {
        self.tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_connected()
    }

    /// Wakes the background reconnect loop early so a newly started service connects promptly.
    pub fn wake_reconnect(&self) {
        self.reconnect_now.store(true, Ordering::SeqCst);
    }

    /// Injects a parsed sample directly in unit tests.
    #[cfg(test)]
    pub fn inject_sample(&self, sample: WireSample, recv_ms: Millis) {
        self.tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ingest(sample, recv_ms);
    }

    pub fn snapshot(
        &self,
        active_slot: Option<&str>,
        telemetry: Option<&BoardTelemetry>,
    ) -> Option<CountersPayload> {
        let now_ms = self.clock.now_ms();
        self.tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot(active_slot, telemetry, now_ms)
    }

    pub fn csv_values(
        &self,
        slot: &str,
        telemetry: &BoardTelemetry,
        now_ms: Millis,
    ) -> Option<CounterCsvValues> {
        self.tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .csv_values(slot, telemetry, now_ms)
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = self.worker.lock()
            && let Some(handle) = slot.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for CountersClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn sleep_until_reconnect(shutdown: &AtomicBool, reconnect_now: &AtomicBool) {
    let steps = RECONNECT_INTERVAL_MS / RECONNECT_STEP_MS;
    for _ in 0..steps {
        if shutdown.load(Ordering::SeqCst) || reconnect_now.swap(false, Ordering::SeqCst) {
            return;
        }
        thread::sleep(Duration::from_millis(RECONNECT_STEP_MS));
    }
}

fn socket_reader_loop(
    socket_path: PathBuf,
    tracker: Arc<Mutex<CounterTracker>>,
    clock: Arc<dyn ObserverClock>,
    shutdown: Arc<AtomicBool>,
    reconnect_now: Arc<AtomicBool>,
) {
    let mut line_buf = Vec::with_capacity(512);
    while !shutdown.load(Ordering::SeqCst) {
        match UnixStream::connect(&socket_path) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(READ_TIMEOUT_MS)));
                tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .on_connect();
                let mut reader = BufReader::new(stream);
                while !shutdown.load(Ordering::SeqCst) {
                    match read_bounded_line(&mut reader, &mut line_buf, MAX_LINE_BYTES) {
                        Ok(None) => break,
                        Ok(Some(line)) => {
                            if let Ok(sample) = parse_protocol_line(&line) {
                                let is_stopped = sample.state == CounterServiceState::Stopped;
                                let now_ms = clock.now_ms();
                                tracker
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .ingest(sample, now_ms);
                                if is_stopped {
                                    break;
                                }
                            }
                        }
                        Err(err)
                            if matches!(
                                err.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                }
                tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .on_disconnect();
                sleep_until_reconnect(&shutdown, &reconnect_now);
            }
            Err(_) => {
                tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .on_disconnect();
                sleep_until_reconnect(&shutdown, &reconnect_now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicU64;

    struct FixedClock {
        now_ms: AtomicU64,
    }

    impl FixedClock {
        fn new(start: Millis) -> Arc<Self> {
            Arc::new(FixedClock {
                now_ms: AtomicU64::new(start),
            })
        }

        fn advance(&self, ms: u64) {
            self.now_ms.fetch_add(ms, Ordering::SeqCst);
        }
    }

    impl ObserverClock for FixedClock {
        fn now_ms(&self) -> Millis {
            self.now_ms.load(Ordering::SeqCst)
        }

        fn sleep_ms(&self, _ms: u64) {}
    }

    fn scratch_dir(label: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        // Keep the path short so Unix domain sockets stay below Linux's 108-byte SUN_LEN limit.
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("home-server-dashboard-scratch")
            .join("gpu-observer")
            .join("counters")
            .join("ui")
            .join(format!("{label}-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn parse_protocol_v1_valid_and_invalid_lines() {
        let line = r#"{"v":1,"t_ms":1700000001000,"window_ms":500,"slot":"0000:03:00.0","state":"counting","l2_fabric_rd_bytes":400000000000,"l2_fabric_wr_bytes":100000000000,"pcie_shader_rd_bytes":null,"pcie_shader_wr_bytes":null,"multiplexed":true,"note":null}"#;
        let parsed = parse_protocol_line(line).expect("valid v1 line");
        assert_eq!(parsed.v, 1);
        assert_eq!(parsed.window_ms, 500);
        assert_eq!(parsed.slot, "0000:03:00.0");
        assert_eq!(parsed.state, CounterServiceState::Counting);
        assert_eq!(parsed.l2_fabric_rd_bytes, Some(400_000_000_000));
        assert_eq!(parsed.l2_fabric_wr_bytes, Some(100_000_000_000));
        assert!(parsed.pcie_shader_rd_bytes.is_none());
        assert!(parsed.multiplexed);

        // Wrong protocol version rejected.
        let bad_v = r#"{"v":2,"t_ms":1,"window_ms":500,"slot":"0000:03:00.0","state":"counting"}"#;
        assert_eq!(
            parse_protocol_line(bad_v),
            Err(ParseError::UnsupportedVersion(2))
        );

        // Invalid slot rejected.
        let bad_slot = r#"{"v":1,"t_ms":1,"window_ms":500,"slot":"../bad","state":"counting"}"#;
        assert!(matches!(
            parse_protocol_line(bad_slot),
            Err(ParseError::InvalidSlot(_))
        ));

        // Empty and malformed JSON rejected.
        assert_eq!(parse_protocol_line("   "), Err(ParseError::Empty));
        assert!(matches!(
            parse_protocol_line("{not json"),
            Err(ParseError::Json(_))
        ));
    }

    #[test]
    fn multiplex_hold_retains_other_pair_across_alternating_windows() {
        let mut tracker = CounterTracker::new();
        tracker.on_connect();

        let tel = BoardTelemetry {
            umc_busy_percent: Some(10),
            uclk_mhz: Some(1258),
            ..Default::default()
        };

        // Window 1: L2 fabric pair only (500 ms window -> 1000 GB/s RD + 524 GB/s WR = 1524 GB/s).
        let l2_sample = parse_protocol_line(
            r#"{"v":1,"t_ms":1000,"window_ms":500,"slot":"0000:03:00.0","state":"counting","l2_fabric_rd_bytes":500000000000,"l2_fabric_wr_bytes":262000000000,"pcie_shader_rd_bytes":null,"pcie_shader_wr_bytes":null,"multiplexed":true,"note":null}"#,
        )
        .unwrap();
        tracker.ingest(l2_sample, 10_000);

        let snap1 = tracker
            .snapshot(Some("0000:03:00.0"), Some(&tel), 10_100)
            .expect("snapshot after L2 window");
        assert!((snap1.l2_fabric_rd_gbps.unwrap() - 1000.0).abs() < 1e-6);
        assert!((snap1.l2_fabric_wr_gbps.unwrap() - 524.0).abs() < 1e-6);
        assert!(snap1.pcie_shader_rd_gbps.is_none());
        assert_eq!(snap1.age_ms, 100);

        // Window 2: PCIe pair only (500 ms window -> 12.5 GB/s RD + 4.0 GB/s WR).
        let pcie_sample = parse_protocol_line(
            r#"{"v":1,"t_ms":1500,"window_ms":500,"slot":"0000:03:00.0","state":"counting","l2_fabric_rd_bytes":null,"l2_fabric_wr_bytes":null,"pcie_shader_rd_bytes":6250000000,"pcie_shader_wr_bytes":2000000000,"multiplexed":true,"note":null}"#,
        )
        .unwrap();
        tracker.ingest(pcie_sample, 10_500);

        let snap2 = tracker
            .snapshot(Some("0000:03:00.0"), Some(&tel), 10_750)
            .expect("snapshot after PCIe window");
        // L2 pair is still held while PCIe pair updates.
        assert!((snap2.l2_fabric_rd_gbps.unwrap() - 1000.0).abs() < 1e-6);
        assert!((snap2.l2_fabric_wr_gbps.unwrap() - 524.0).abs() < 1e-6);
        assert_eq!(snap2.l2_fabric_age_ms, Some(750));
        assert!((snap2.pcie_shader_rd_gbps.unwrap() - 12.5).abs() < 1e-6);
        assert!((snap2.pcie_shader_wr_gbps.unwrap() - 4.0).abs() < 1e-6);
        assert_eq!(snap2.pcie_shader_age_ms, Some(250));
        assert_eq!(snap2.age_ms, 250);

        // Wrong slot returns None so we never attribute one card's counters to another.
        assert!(
            tracker
                .snapshot(Some("0000:08:00.0"), Some(&tel), 10_750)
                .is_none()
        );

        // Conflict clears held rates and reports note.
        let conflict = parse_protocol_line(
            r#"{"v":1,"t_ms":2000,"window_ms":0,"slot":"0000:03:00.0","state":"conflict","multiplexed":true,"note":"rocprofv3 active"}"#,
        )
        .unwrap();
        tracker.ingest(conflict, 11_000);
        let snap_c = tracker
            .snapshot(Some("0000:03:00.0"), Some(&tel), 11_050)
            .expect("conflict snapshot");
        assert_eq!(snap_c.state, CounterServiceState::Conflict);
        assert_eq!(snap_c.note.as_deref(), Some("rocprofv3 active"));
        assert!(snap_c.l2_fabric_rd_gbps.is_none());
        assert!(snap_c.pcie_shader_rd_gbps.is_none());
        assert!(snap_c.ic_estimate.is_none());

        // Stopped clears everything so UI returns to "not measured".
        let stopped = parse_protocol_line(
            r#"{"v":1,"t_ms":2500,"window_ms":0,"slot":"0000:03:00.0","state":"stopped","note":"ttl"}"#,
        )
        .unwrap();
        tracker.ingest(stopped, 11_500);
        assert!(
            tracker
                .snapshot(Some("0000:03:00.0"), Some(&tel), 11_550)
                .is_none()
        );
    }

    #[test]
    fn infinity_cache_estimate_maths_matches_findings_and_handles_edge_cases() {
        // FINDINGS.md section 2.2 example: 1524 GB/s L2out at 1258 MHz UCLK (peak 644.096 GB/s), 10% UMC.
        let high_hit = estimate_infinity_cache(1000.0, 524.0, Some(10), Some(1258));
        assert_eq!(high_hit.status, IcEstimateStatus::Estimate);
        assert!((high_hit.peak_dram_gbps.unwrap() - 644.096).abs() < 1e-6);
        assert!((high_hit.dram_est_gbps.unwrap() - 64.4096).abs() < 1e-6);
        let expected_hit = (1.0 - 64.4096 / 1524.0) * 100.0;
        let expected_lb = (1.0 - 644.096 / 1524.0) * 100.0;
        assert!((high_hit.hit_est_pct.unwrap() - expected_hit).abs() < 1e-4);
        assert!((high_hit.lower_bound_pct.unwrap() - expected_lb).abs() < 1e-4);
        assert!((high_hit.lower_bound_pct.unwrap() - 57.7365).abs() < 0.01);

        // < 5 GB/s threshold -> "too little traffic", hit_est_pct is None.
        let low = estimate_infinity_cache(2.0, 2.99, Some(20), Some(1258));
        assert_eq!(low.status, IcEstimateStatus::TooLittleTraffic);
        assert!(low.hit_est_pct.is_none());
        assert_eq!(low.lower_bound_pct, Some(0.0));

        // Exactly 5.0 GB/s with 0% UMC -> clamped to 100%, lower bound 0%.
        let at_thresh = estimate_infinity_cache(5.0, 0.0, Some(0), Some(1258));
        assert_eq!(at_thresh.status, IcEstimateStatus::Estimate);
        assert!((at_thresh.hit_est_pct.unwrap() - 100.0).abs() < 1e-6);
        assert_eq!(at_thresh.lower_bound_pct, Some(0.0));

        // DRAM_est > L2out (e.g. random misses or display/copy traffic inflating UMC busy) -> clamped to 0%.
        let clamped_low = estimate_infinity_cache(100.0, 0.0, Some(90), Some(1258));
        assert_eq!(clamped_low.status, IcEstimateStatus::Estimate);
        assert_eq!(clamped_low.hit_est_pct, Some(0.0));
        assert_eq!(clamped_low.lower_bound_pct, Some(0.0));

        // Missing UCLK or UMC -> NoTelemetry.
        let no_tel = estimate_infinity_cache(200.0, 50.0, None, Some(1258));
        assert_eq!(no_tel.status, IcEstimateStatus::NoTelemetry);
        assert!(no_tel.hit_est_pct.is_none());
        assert_eq!(no_tel.lower_bound_pct, Some(0.0));

        let zero_uclk = estimate_infinity_cache(200.0, 50.0, Some(30), Some(0));
        assert_eq!(zero_uclk.status, IcEstimateStatus::NoTelemetry);
        assert!(zero_uclk.hit_est_pct.is_none());
        assert!(zero_uclk.lower_bound_pct.is_none());
    }

    #[test]
    fn unix_socket_client_reads_fake_service_and_clears_on_close() {
        let dir = scratch_dir("s");
        let sock_path = dir.join("c.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let clock = FixedClock::new(50_000);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            writeln!(
                stream,
                r#"{{"v":1,"t_ms":50000,"window_ms":500,"slot":"0000:03:00.0","state":"counting","l2_fabric_rd_bytes":600000000000,"l2_fabric_wr_bytes":100000000000,"pcie_shader_rd_bytes":null,"pcie_shader_wr_bytes":null,"multiplexed":true,"note":null}}"#
            )
            .unwrap();
            writeln!(
                stream,
                r#"{{"v":1,"t_ms":50500,"window_ms":500,"slot":"0000:03:00.0","state":"counting","l2_fabric_rd_bytes":null,"l2_fabric_wr_bytes":null,"pcie_shader_rd_bytes":5000000000,"pcie_shader_wr_bytes":1500000000,"multiplexed":true,"note":null}}"#
            )
            .unwrap();
            stream.flush().unwrap();
            // Keep socket open briefly so the client observes both pairs, then drop.
            thread::sleep(Duration::from_millis(250));
        });

        let client = CountersClient::spawn(sock_path.clone(), clock.clone()).unwrap();
        let tel = BoardTelemetry {
            umc_busy_percent: Some(25),
            uclk_mhz: Some(1258),
            ..Default::default()
        };

        let mut got = None;
        for _ in 0..40 {
            if let Some(snap) = client.snapshot(Some("0000:03:00.0"), Some(&tel))
                && snap.l2_fabric_rd_gbps.is_some()
                && snap.pcie_shader_rd_gbps.is_some()
            {
                got = Some(snap);
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let snap = got.expect("expected both multiplexed pairs from fake Unix socket");
        assert!((snap.l2_fabric_rd_gbps.unwrap() - 1200.0).abs() < 1e-6);
        assert!((snap.l2_fabric_wr_gbps.unwrap() - 200.0).abs() < 1e-6);
        assert!((snap.pcie_shader_rd_gbps.unwrap() - 10.0).abs() < 1e-6);
        assert!((snap.pcie_shader_wr_gbps.unwrap() - 3.0).abs() < 1e-6);
        let ic = snap.ic_estimate.expect("IC estimate populated");
        assert_eq!(ic.status, IcEstimateStatus::Estimate);
        assert!(ic.hit_est_pct.unwrap() > 80.0);
        assert!(ic.lower_bound_pct.unwrap() > 50.0);

        clock.advance(200);
        let csv = client
            .csv_values("0000:03:00.0", &tel, clock.now_ms())
            .expect("CSV values populated");
        assert!(csv.ic_hit_est_pct.unwrap() > 80.0);
        assert!((csv.pcie_shader_rd_gbps.unwrap() - 10.0).abs() < 1e-6);
        assert!((csv.pcie_shader_wr_gbps.unwrap() - 3.0).abs() < 1e-6);

        // Once server closes and socket is removed, client returns to None ("not measured").
        server.join().unwrap();
        let _ = fs::remove_file(&sock_path);
        let mut cleared = false;
        for _ in 0..40 {
            if client.snapshot(Some("0000:03:00.0"), Some(&tel)).is_none() {
                cleared = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(cleared, "expected snapshot to clear after server closed");

        client.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn absent_socket_never_fails_and_returns_none() {
        let dir = scratch_dir("a");
        let missing = dir.join("none.sock");
        let clock = FixedClock::new(1000);
        let client = CountersClient::spawn(missing, clock).unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(client.snapshot(Some("0000:03:00.0"), None).is_none());
        client.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
