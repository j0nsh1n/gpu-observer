//! On-demand 100 ms GPU observer: pure GFXOFF gate state machine, 60-second
//! ring buffer, bounded CSV logger, and dedicated worker thread.
//!
//! Runs independently of the 5-second `Collector`. When no viewer lease is
//! active and CSV recording is off, the worker blocks on a condition variable
//! with zero CPU use, zero sysfs reads, and zero open `/dev/dri` descriptors.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::clock::{Date, DayClock, LibcClock, Millis, now_millis};
use crate::fdinfo::{self, GpuProcess, ProcessTracker};
use crate::gpu_mmr::{
    self, ChipLayout, DiscoveryResult, Gfx12MmrReader, Gfx12Target, MmrError, RawGfx12Sample,
    SePercentages, UnitPercentages, WindowAccumulator,
};
use crate::gpu_table::{self, TableReading};

/// Schema version for `GET /api/gpu/live`.
pub const OBSERVER_SCHEMA_VERSION: u32 = 1;
/// Outer frame period in milliseconds (10 Hz).
pub const SAMPLE_PERIOD_MS: u64 = 100;
/// Inner MMR polling interval (2 ms = 50 samples per 100 ms frame, 2% step).
pub const MMR_INNER_INTERVAL_MS: u64 = 2;
/// Target inner MMR samples per 100 ms frame.
pub const MMR_SAMPLES_PER_FRAME: u32 = 50;
/// In-memory rolling history: 600 frames = 60 seconds at 100 ms.
pub const RING_CAPACITY: usize = 600;
/// Maximum frames returned per `GET /api/gpu/live?after=<seq>` call.
pub const MAX_FRAMES_PER_POLL: usize = 20;
/// Busy percentage at or above which `Auto` mode opens the render node.
pub const ACTIVE_BUSY_THRESHOLD: u32 = 5;
/// Hold-off duration before closing the render node after GPU activity stops.
pub const HOLD_OFF_MS: u64 = 3_000;
/// How long one `GET /api/gpu/live` keeps the on-demand worker awake.
pub const VIEWER_LEASE_MS: u64 = 3_000;
/// Auto-revert `ForceOn` back to `Auto` after 15 min with no Observer tab open.
pub const FORCE_ON_AUTO_REVERT_MS: u64 = 15 * 60 * 1_000;
/// Backoff after an MMR open/ioctl error before retrying.
pub const ERROR_BACKOFF_MS: u64 = 2_000;
/// Refresh cadence for the lightweight `/sys/class/kfd/kfd/proc/` scan.
pub const KFD_REFRESH_INTERVAL_MS: u64 = 2_000;
/// Default per-file CSV size cap: 100 MiB.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
/// Default folder CSV total cap: 500 MiB (oldest recordings removed first).
pub const DEFAULT_MAX_FOLDER_BYTES: u64 = 500 * 1024 * 1024;
/// Flush CSV buffer every N rows (10 rows = 1 s at 10 Hz).
const CSV_FLUSH_EVERY_ROWS: u64 = 10;
/// Maximum `gpu_metrics` sysfs read size (table is 120 bytes).
const TABLE_READ_LIMIT: u64 = 4096;

pub const MATRIX_NOTE: &str = "RX 9070 XT (gfx1201) has no hardware WMMA/matrix counter; \
WMMA work counts inside general shader activity. An opt-in Vulkan layer is planned later.";

/// User-controlled register-polling mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserverMode {
    /// Open render node only while GPU is actively in use (default).
    #[default]
    Auto,
    /// Open render node even while idle (reverts to Auto after 15 min with no viewer).
    ForceOn,
    /// Sysfs telemetry only; never open `/dev/dri/renderD*`.
    Off,
}

/// Whether the render node is currently open or closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GateState {
    #[default]
    Closed,
    Open,
}

/// Read-only activity signals collected without opening `/dev/dri`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActivitySignals {
    pub gpu_busy_percent: Option<u32>,
    pub mem_busy_percent: Option<u32>,
    /// True when `/proc/PID/fdinfo` showed >= 5% DRM engine activity for this card.
    pub drm_client_active: bool,
    /// True when `/sys/class/kfd/kfd/proc/` has an active client entry.
    pub kfd_client_active: bool,
}

impl ActivitySignals {
    pub fn is_gpu_in_use(&self) -> bool {
        self.gpu_busy_percent
            .is_some_and(|v| v >= ACTIVE_BUSY_THRESHOLD)
            || self
                .mem_busy_percent
                .is_some_and(|v| v >= ACTIVE_BUSY_THRESHOLD)
            || self.drm_client_active
            || self.kfd_client_active
    }
}

/// Inputs to one step of the pure GFXOFF gate state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateInput {
    pub now_ms: Millis,
    pub viewer_active: bool,
    pub logging_active: bool,
    pub is_gfx12: bool,
    pub activity: ActivitySignals,
}

/// Transition produced by [`GfxOffGate::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateAction {
    StayClosed,
    Open,
    StayOpen,
    Close,
}

/// Pure, clock-injected GFXOFF gate state machine.
///
/// Invariant: when [`GateState::Closed`], no `/dev/dri/renderD*` file
/// descriptor may be held open.
#[derive(Debug, Clone, Default)]
pub struct GfxOffGate {
    mode: ObserverMode,
    state: GateState,
    idle_since_ms: Option<Millis>,
    no_viewer_since_ms: Option<Millis>,
    backoff_until_ms: Option<Millis>,
    close_immediately_if_idle: bool,
}

impl GfxOffGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Undoes an `Open` decision the caller did not carry out, so the next
    /// step decides from a closed descriptor again.
    pub fn mark_closed(&mut self) {
        self.state = GateState::Closed;
    }

    pub fn mode(&self) -> ObserverMode {
        self.mode
    }

    pub fn state(&self) -> GateState {
        self.state
    }

    pub fn in_backoff(&self, now_ms: Millis) -> bool {
        self.backoff_until_ms.is_some_and(|until| now_ms < until)
    }

    /// Updates mode. Switching from `ForceOn` back to `Auto` marks the gate to
    /// close immediately on the next tick if the GPU is idle (no 3 s wait).
    pub fn set_mode(&mut self, mode: ObserverMode) {
        if self.mode == ObserverMode::ForceOn && mode == ObserverMode::Auto {
            self.close_immediately_if_idle = true;
        } else if mode != ObserverMode::Auto {
            self.close_immediately_if_idle = false;
        }
        if mode == ObserverMode::ForceOn {
            self.no_viewer_since_ms = None;
            self.backoff_until_ms = None;
        }
        self.mode = mode;
    }

    /// Forces the gate closed and enters a short backoff after an open/ioctl error.
    pub fn record_error(&mut self, now_ms: Millis) {
        self.state = GateState::Closed;
        self.idle_since_ms = None;
        self.close_immediately_if_idle = false;
        self.backoff_until_ms = Some(now_ms.saturating_add(ERROR_BACKOFF_MS));
    }

    /// Evaluates one tick and returns whether the caller must open, keep open,
    /// close, or keep closed the render-node descriptor.
    pub fn step(&mut self, input: GateInput) -> GateAction {
        // Track viewer absence for the 15-minute ForceOn safety auto-revert.
        if input.viewer_active {
            self.no_viewer_since_ms = None;
        } else {
            let since = *self.no_viewer_since_ms.get_or_insert(input.now_ms);
            if self.mode == ObserverMode::ForceOn
                && input.now_ms.saturating_sub(since) >= FORCE_ON_AUTO_REVERT_MS
            {
                self.mode = ObserverMode::Auto;
                self.close_immediately_if_idle = true;
            }
        }

        let sampler_active = input.viewer_active || input.logging_active;
        let gpu_in_use = input.activity.is_gpu_in_use();

        if self.backoff_until_ms.is_some_and(|u| input.now_ms >= u) {
            self.backoff_until_ms = None;
        }

        let desired = if !sampler_active
            || !input.is_gfx12
            || self.mode == ObserverMode::Off
            || self.in_backoff(input.now_ms)
        {
            self.idle_since_ms = None;
            self.close_immediately_if_idle = false;
            GateState::Closed
        } else if self.mode == ObserverMode::ForceOn || gpu_in_use {
            self.idle_since_ms = None;
            self.close_immediately_if_idle = false;
            GateState::Open
        } else {
            // Auto mode and GPU is idle.
            match self.state {
                GateState::Closed => {
                    self.idle_since_ms = None;
                    self.close_immediately_if_idle = false;
                    GateState::Closed
                }
                GateState::Open => {
                    if self.close_immediately_if_idle {
                        self.idle_since_ms = None;
                        self.close_immediately_if_idle = false;
                        GateState::Closed
                    } else {
                        let since = *self.idle_since_ms.get_or_insert(input.now_ms);
                        if input.now_ms.saturating_sub(since) >= HOLD_OFF_MS {
                            self.idle_since_ms = None;
                            GateState::Closed
                        } else {
                            GateState::Open
                        }
                    }
                }
            }
        };

        let action = match (self.state, desired) {
            (GateState::Closed, GateState::Closed) => GateAction::StayClosed,
            (GateState::Closed, GateState::Open) => GateAction::Open,
            (GateState::Open, GateState::Open) => GateAction::StayOpen,
            (GateState::Open, GateState::Closed) => GateAction::Close,
        };
        self.state = desired;
        action
    }
}

/// Register-polling state reported on each frame and CSV row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MmrState {
    Active,
    IdleGated,
    Unsupported,
    Error,
}

impl MmrState {
    pub fn as_str(self) -> &'static str {
        match self {
            MmrState::Active => "active",
            MmrState::IdleGated => "idle_gated",
            MmrState::Unsupported => "unsupported",
            MmrState::Error => "error",
        }
    }
}

/// Board telemetry collected once per 100 ms frame from sysfs and `gpu_metrics`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BoardTelemetry {
    pub gpu_busy_percent: Option<u32>,
    pub umc_busy_percent: Option<u32>,
    pub vcn_busy_percent: Option<u32>,
    pub gfxclk_mhz: Option<u16>,
    pub uclk_mhz: Option<u16>,
    pub socclk_mhz: Option<u16>,
    pub vclk0_mhz: Option<u16>,
    pub dclk0_mhz: Option<u16>,
    /// As reported by `gpu_metrics` v1.3 `average_socket_power`; never true power.
    pub reported_power_w: Option<u16>,
    pub energy_accumulator: Option<u64>,
    pub temp_edge_c: Option<u16>,
    pub temp_hotspot_c: Option<u16>,
    pub temp_mem_c: Option<u16>,
    pub temp_vrgfx_c: Option<u16>,
    pub temp_vrsoc_c: Option<u16>,
    pub temp_vrmem_c: Option<u16>,
    pub voltage_gfx_mv: Option<u16>,
    pub voltage_soc_mv: Option<u16>,
    pub voltage_mem_mv: Option<u16>,
    pub fan_rpm: Option<u16>,
    pub pcie_width: Option<u16>,
    pub pcie_speed_gts: Option<f64>,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub throttle_names: Vec<String>,
    pub throttle_raw: Option<u64>,
}

/// Optional hardware-counter values recorded in trailing CSV columns (empty when absent).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CounterCsvValues {
    pub ic_hit_est_pct: Option<f64>,
    pub ic_hit_lower_bound_pct: Option<f64>,
    pub pcie_shader_rd_gbps: Option<f64>,
    pub pcie_shader_wr_gbps: Option<f64>,
}

/// Callback supplying optional per-frame hardware-counter CSV values for `(slot, telemetry, now_ms)`.
pub type CounterCsvProvider =
    Arc<dyn Fn(&str, &BoardTelemetry, Millis) -> Option<CounterCsvValues> + Send + Sync>;

/// One 100 ms observer frame stored in the 60 s ring buffer and serialized to JSON/CSV.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ObserverFrame {
    pub seq: u64,
    pub t: Millis,
    pub mmr_state: MmrState,
    pub mmr_note: Option<String>,
    /// Sanitized error note without local `/dev/dri/...` path (used for non-loopback).
    #[serde(skip)]
    pub public_mmr_note: Option<String>,
    pub mmr_samples: u32,
    pub units: Option<UnitPercentages>,
    pub se: Option<[SePercentages; 4]>,
    pub telemetry: BoardTelemetry,
    /// Optional trailing CSV counter values (empty in CSV when absent).
    #[serde(skip)]
    pub counter_csv: Option<CounterCsvValues>,
}

impl ObserverFrame {
    /// Returns a copy with any host-local path stripped from `mmr_note`.
    pub fn sanitized_for_remote(&self) -> Self {
        let mut copy = self.clone();
        if let Some(public) = &self.public_mmr_note {
            copy.mmr_note = Some(public.clone());
        }
        copy
    }
}

/// Current CSV recording state reported in `GET /api/gpu/live` and `POST /api/gpu/log`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LoggingStatus {
    pub active: bool,
    pub filename: Option<String>,
    /// Populated only for loopback viewers; `None` over Tailscale.
    pub path: Option<String>,
    pub rows: u64,
    pub bytes: u64,
    pub max_bytes: u64,
    pub started_at: Option<Millis>,
    pub stopped_reason: Option<String>,
}

impl LoggingStatus {
    pub fn sanitized_for_remote(&self) -> Self {
        let mut copy = self.clone();
        copy.path = None;
        copy
    }
}

/// JSON payload for `GET /api/gpu/live`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveResponse {
    pub schema_version: u32,
    pub server_time: Millis,
    pub slot: Option<String>,
    pub card: Option<String>,
    pub model: Option<String>,
    pub gc_version: Option<String>,
    pub mmr_supported: bool,
    pub chip_layout: Option<ChipLayout>,
    pub mode: ObserverMode,
    pub controllable: bool,
    pub sample_period_ms: u64,
    pub mmr_samples_per_frame: u32,
    pub matrix_note: &'static str,
    pub logging: LoggingStatus,
    pub frames: Vec<ObserverFrame>,
}

// ---------------------------------------------------------------------------
// Bounded CSV logger
// ---------------------------------------------------------------------------

/// Default CSV folder for a given application name:
/// `$XDG_STATE_HOME/<app_name>/gpu-logs/` (fallback
/// `$HOME/.local/state/<app_name>/gpu-logs/`).
pub fn default_log_dir_for(app_name: &str) -> Option<PathBuf> {
    let abs = |key: &str| {
        let p = PathBuf::from(std::env::var_os(key)?);
        p.is_absolute().then_some(p)
    };
    let base = abs("XDG_STATE_HOME")
        .or_else(|| abs("HOME").map(|home| home.join(".local").join("state")))?;
    Some(base.join(app_name).join("gpu-logs"))
}

/// Default CSV folder: `$XDG_STATE_HOME/gpu-observer/gpu-logs/`
/// (fallback `$HOME/.local/state/gpu-observer/gpu-logs/`).
pub fn default_log_dir() -> Option<PathBuf> {
    default_log_dir_for("gpu-observer")
}

/// Errors returned when starting CSV logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogError {
    AlreadyRecording,
    CapExceeded(String),
    Io(String),
}

impl std::fmt::Display for LogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogError::AlreadyRecording => write!(f, "A GPU log is already recording."),
            LogError::CapExceeded(msg) => write!(f, "{msg}"),
            LogError::Io(msg) => write!(f, "{msg}"),
        }
    }
}

/// Exact CSV column list (5 metadata + 24 pipeline units + 52 SE + 26 telemetry + 4 counters = 111).
pub const CSV_COLUMNS: [&str; 111] = [
    // Metadata (5)
    "time_iso",
    "elapsed_ms",
    "seq",
    "mmr_state",
    "mmr_samples",
    // Top-level pipeline units (24)
    "gui_pct",
    "cpg_pct",
    "cpc_pct",
    "mec1_pct",
    "mec2_pct",
    "cpf_pct",
    "cp_coh_pct",
    "rlc_pct",
    "spi_pct",
    "sx_pct",
    "ge_pct",
    "pa_pct",
    "sc_pct",
    "bci_pct",
    "db_pct",
    "cb_pct",
    "ta_pct",
    "tcp_pct",
    "ea_pct",
    "ea_link_pct",
    "utcl2_pct",
    "sdma_pct",
    "sdma0_pct",
    "sdma1_pct",
    // SE0 (13)
    "se0_cb_pct",
    "se0_db_pct",
    "se0_sc_pct",
    "se0_spi_pct",
    "se0_sx_pct",
    "se0_ta_pct",
    "se0_pa_pct",
    "se0_bci_pct",
    "se0_pc_pct",
    "se0_gl1xcc_pct",
    "se0_gl1cc_pct",
    "se0_tcp_pct",
    "se0_utcl1_pct",
    // SE1 (13)
    "se1_cb_pct",
    "se1_db_pct",
    "se1_sc_pct",
    "se1_spi_pct",
    "se1_sx_pct",
    "se1_ta_pct",
    "se1_pa_pct",
    "se1_bci_pct",
    "se1_pc_pct",
    "se1_gl1xcc_pct",
    "se1_gl1cc_pct",
    "se1_tcp_pct",
    "se1_utcl1_pct",
    // SE2 (13)
    "se2_cb_pct",
    "se2_db_pct",
    "se2_sc_pct",
    "se2_spi_pct",
    "se2_sx_pct",
    "se2_ta_pct",
    "se2_pa_pct",
    "se2_bci_pct",
    "se2_pc_pct",
    "se2_gl1xcc_pct",
    "se2_gl1cc_pct",
    "se2_tcp_pct",
    "se2_utcl1_pct",
    // SE3 (13)
    "se3_cb_pct",
    "se3_db_pct",
    "se3_sc_pct",
    "se3_spi_pct",
    "se3_sx_pct",
    "se3_ta_pct",
    "se3_pa_pct",
    "se3_bci_pct",
    "se3_pc_pct",
    "se3_gl1xcc_pct",
    "se3_gl1cc_pct",
    "se3_tcp_pct",
    "se3_utcl1_pct",
    // Board telemetry (26)
    "gpu_busy_pct",
    "umc_busy_pct",
    "vcn_busy_pct",
    "gfxclk_mhz",
    "uclk_mhz",
    "socclk_mhz",
    "vclk0_mhz",
    "dclk0_mhz",
    "reported_power_w",
    "energy_accumulator",
    "temp_edge_c",
    "temp_hotspot_c",
    "temp_mem_c",
    "temp_vrgfx_c",
    "temp_vrsoc_c",
    "temp_vrmem_c",
    "voltage_gfx_mv",
    "voltage_soc_mv",
    "voltage_mem_mv",
    "fan_rpm",
    "pcie_width",
    "pcie_speed_gts",
    "vram_used_bytes",
    "vram_total_bytes",
    "throttle_names",
    "throttle_raw_hex",
    // Optional root hardware counters (4; empty when service is absent)
    "ic_hit_est_pct",
    "ic_hit_lower_bound_pct",
    "pcie_shader_rd_gbps",
    "pcie_shader_wr_gbps",
];

fn local_parts(ms: Millis, clock: &dyn DayClock) -> (Date, u32, u32, u32, u32, i32) {
    let utc_s = (ms / 1000) as i64;
    let millis = (ms % 1000) as u32;
    let offset_s = clock.offset_s(ms as i64);
    let local_s = utc_s + i64::from(offset_s);
    let date = Date::from_days(local_s.div_euclid(86_400));
    let sod = local_s.rem_euclid(86_400) as u32;
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    (date, hour, minute, second, millis, offset_s)
}

fn format_time_iso(ms: Millis, clock: &dyn DayClock) -> String {
    let (date, h, m, s, millis, offset_s) = local_parts(ms, clock);
    let sign = if offset_s < 0 { '-' } else { '+' };
    let abs = offset_s.unsigned_abs();
    let oh = abs / 3600;
    let om = (abs % 3600) / 60;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}{sign}{:02}:{:02}",
        date.year, date.month, date.day, h, m, s, millis, oh, om
    )
}

fn format_filename_stamp(ms: Millis, clock: &dyn DayClock) -> String {
    let (date, h, m, s, _, _) = local_parts(ms, clock);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        date.year, date.month, date.day, h, m, s
    )
}

fn sanitize_slot_for_filename(slot: &str) -> String {
    let out: String = slot
        .chars()
        .map(|c| match c {
            ':' => '-',
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' | '_' => c,
            _ => '-',
        })
        .collect();
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

fn csv_escape_field(text: &str) -> String {
    if text.contains([',', '"', '\r', '\n']) {
        let escaped = text.replace('"', "\"\"");
        format!("\"{escaped}\"")
    } else {
        text.to_string()
    }
}

fn push_opt_display<T: std::fmt::Display>(row: &mut String, val: Option<T>) {
    row.push(',');
    if let Some(v) = val {
        use std::fmt::Write as _;
        let _ = write!(row, "{v}");
    }
}

fn push_opt_f64_1(row: &mut String, val: Option<f64>) {
    row.push(',');
    if let Some(v) = val {
        use std::fmt::Write as _;
        let _ = write!(row, "{v:.1}");
    }
}

fn push_opt_f64_2(row: &mut String, val: Option<f64>) {
    row.push(',');
    if let Some(v) = val {
        use std::fmt::Write as _;
        let _ = write!(row, "{v:.2}");
    }
}

/// Formats the CSV header line with trailing LF.
pub fn format_csv_header() -> String {
    let mut s = CSV_COLUMNS.join(",");
    s.push('\n');
    s
}

/// Formats one observer frame as an RFC 4180 CSV row with trailing LF.
/// Missing or idle-gated fields are empty cells, never `0` or `65535`.
pub fn format_csv_row(frame: &ObserverFrame, started_at: Millis, clock: &dyn DayClock) -> String {
    use std::fmt::Write as _;
    let mut row = String::with_capacity(640);
    let elapsed_ms = frame.t.saturating_sub(started_at);
    let _ = write!(
        row,
        "{},{},{},{},{}",
        format_time_iso(frame.t, clock),
        elapsed_ms,
        frame.seq,
        frame.mmr_state.as_str(),
        frame.mmr_samples
    );

    // 24 top-level MMR pipeline units (empty cells unless mmr_state == active).
    if let Some(u) = frame.units {
        for val in [
            u.gui, u.cpg, u.cpc, u.mec1, u.mec2, u.cpf, u.cp_coh, u.rlc, u.spi, u.sx, u.ge, u.pa,
            u.sc, u.bci, u.db, u.cb, u.ta, u.tcp, u.ea, u.ea_link, u.utcl2, u.sdma, u.sdma0,
            u.sdma1,
        ] {
            push_opt_f64_1(&mut row, Some(val));
        }
    } else {
        for _ in 0..24 {
            row.push(',');
        }
    }

    // 4 x 13 Shader Engine sub-units (empty cells unless mmr_state == active).
    if let Some(ses) = frame.se {
        for s in ses {
            for val in [
                s.cb, s.db, s.sc, s.spi, s.sx, s.ta, s.pa, s.bci, s.pc, s.gl1xcc, s.gl1cc, s.tcp,
                s.utcl1,
            ] {
                push_opt_f64_1(&mut row, Some(val));
            }
        }
    } else {
        for _ in 0..52 {
            row.push(',');
        }
    }

    // 26 board telemetry fields.
    let tel = &frame.telemetry;
    push_opt_display(&mut row, tel.gpu_busy_percent);
    push_opt_display(&mut row, tel.umc_busy_percent);
    push_opt_display(&mut row, tel.vcn_busy_percent);
    push_opt_display(&mut row, tel.gfxclk_mhz);
    push_opt_display(&mut row, tel.uclk_mhz);
    push_opt_display(&mut row, tel.socclk_mhz);
    push_opt_display(&mut row, tel.vclk0_mhz);
    push_opt_display(&mut row, tel.dclk0_mhz);
    push_opt_display(&mut row, tel.reported_power_w);
    push_opt_display(&mut row, tel.energy_accumulator);
    push_opt_display(&mut row, tel.temp_edge_c);
    push_opt_display(&mut row, tel.temp_hotspot_c);
    push_opt_display(&mut row, tel.temp_mem_c);
    push_opt_display(&mut row, tel.temp_vrgfx_c);
    push_opt_display(&mut row, tel.temp_vrsoc_c);
    push_opt_display(&mut row, tel.temp_vrmem_c);
    push_opt_display(&mut row, tel.voltage_gfx_mv);
    push_opt_display(&mut row, tel.voltage_soc_mv);
    push_opt_display(&mut row, tel.voltage_mem_mv);
    push_opt_display(&mut row, tel.fan_rpm);
    push_opt_display(&mut row, tel.pcie_width);
    push_opt_f64_1(&mut row, tel.pcie_speed_gts);
    push_opt_display(&mut row, tel.vram_used_bytes);
    push_opt_display(&mut row, tel.vram_total_bytes);
    row.push(',');
    if !tel.throttle_names.is_empty() {
        let joined = tel.throttle_names.join(";");
        row.push_str(&csv_escape_field(&joined));
    }
    row.push(',');
    if let Some(raw) = tel.throttle_raw {
        let _ = write!(row, "0x{raw:x}");
    }
    let counters = frame.counter_csv.unwrap_or_default();
    push_opt_f64_1(&mut row, counters.ic_hit_est_pct);
    push_opt_f64_1(&mut row, counters.ic_hit_lower_bound_pct);
    push_opt_f64_2(&mut row, counters.pcie_shader_rd_gbps);
    push_opt_f64_2(&mut row, counters.pcie_shader_wr_gbps);
    row.push('\n');
    row
}

struct ActiveCsv {
    writer: BufWriter<File>,
    filename: String,
    path: PathBuf,
    rows: u64,
    bytes: u64,
    started_at: Millis,
    rows_since_flush: u64,
}

/// Bounded timestamped CSV logger for 100 ms GPU observer frames.
pub struct CsvLogger {
    dir: PathBuf,
    max_file_bytes: u64,
    max_folder_bytes: u64,
    clock: Box<dyn DayClock + Send>,
    active: Option<ActiveCsv>,
    last_status: LoggingStatus,
}

impl CsvLogger {
    pub fn new(dir: PathBuf) -> Self {
        Self::with_caps_and_clock(
            dir,
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(LibcClock),
        )
    }

    pub fn with_caps_and_clock(
        dir: PathBuf,
        max_file_bytes: u64,
        max_folder_bytes: u64,
        clock: Box<dyn DayClock + Send>,
    ) -> Self {
        CsvLogger {
            dir,
            max_file_bytes,
            max_folder_bytes,
            clock,
            active: None,
            last_status: LoggingStatus {
                max_bytes: max_file_bytes,
                ..Default::default()
            },
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn status(&self) -> LoggingStatus {
        if let Some(a) = &self.active {
            LoggingStatus {
                active: true,
                filename: Some(a.filename.clone()),
                path: Some(a.path.display().to_string()),
                rows: a.rows,
                bytes: a.bytes,
                max_bytes: self.max_file_bytes,
                started_at: Some(a.started_at),
                stopped_reason: None,
            }
        } else {
            self.last_status.clone()
        }
    }

    /// Scans `self.dir` and removes the oldest finished `gpu-observer-*.csv`
    /// files until `total_bytes + needed_bytes <= max_folder_bytes`.
    fn prune_folder_for(&self, needed_bytes: u64, exclude_name: Option<&str>) -> io::Result<u64> {
        let mut total: u64 = 0;
        let mut prunable: Vec<(String, PathBuf, u64)> = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if !meta.is_file() {
                continue;
            }
            let len = meta.len();
            total = total.saturating_add(len);
            let name = entry.file_name().to_string_lossy().into_owned();
            if exclude_name == Some(name.as_str()) {
                continue;
            }
            if name.starts_with("gpu-observer-") && name.ends_with(".csv") {
                prunable.push((name, entry.path(), len));
            }
        }
        if total.saturating_add(needed_bytes) <= self.max_folder_bytes {
            return Ok(total);
        }
        // Filenames embed YYYYMMDD-HHMMSS, so lexicographic order is oldest-first
        // for a given slot; sorting by (mtime, name) handles mixed slots cleanly.
        prunable.sort_by(|a, b| {
            let ma = fs::metadata(&a.1).and_then(|m| m.modified()).ok();
            let mb = fs::metadata(&b.1).and_then(|m| m.modified()).ok();
            ma.cmp(&mb).then_with(|| a.0.cmp(&b.0))
        });
        for (_, path, len) in prunable {
            if total.saturating_add(needed_bytes) <= self.max_folder_bytes {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
        Ok(total)
    }

    /// Starts a new timestamped CSV recording in `self.dir`.
    pub fn start(&mut self, slot: &str, now_ms: Millis) -> Result<LoggingStatus, LogError> {
        if self.active.is_some() {
            return Err(LogError::AlreadyRecording);
        }
        fs::create_dir_all(&self.dir)
            .map_err(|e| LogError::Io(format!("could not create log directory: {e}")))?;

        let header = format_csv_header();
        let header_len = header.len() as u64;
        if header_len > self.max_file_bytes {
            return Err(LogError::CapExceeded(
                "file size cap is smaller than the CSV header".to_string(),
            ));
        }
        let folder_bytes = self
            .prune_folder_for(header_len, None)
            .map_err(|e| LogError::Io(format!("could not inspect log directory: {e}")))?;
        if folder_bytes.saturating_add(header_len) > self.max_folder_bytes {
            return Err(LogError::CapExceeded(
                "gpu-logs folder is full and cannot fit a new recording".to_string(),
            ));
        }

        let safe_slot = sanitize_slot_for_filename(slot);
        let stamp = format_filename_stamp(now_ms, self.clock.as_ref());
        let (filename, path, file) = self.create_unique_file(&safe_slot, &stamp)?;
        let mut writer = BufWriter::new(file);
        writer
            .write_all(header.as_bytes())
            .and_then(|()| writer.flush())
            .map_err(|e| {
                let _ = fs::remove_file(&path);
                LogError::Io(format!("could not write CSV header: {e}"))
            })?;

        self.active = Some(ActiveCsv {
            writer,
            filename,
            path,
            rows: 0,
            bytes: header_len,
            started_at: now_ms,
            rows_since_flush: 0,
        });
        Ok(self.status())
    }

    fn create_unique_file(
        &self,
        safe_slot: &str,
        stamp: &str,
    ) -> Result<(String, PathBuf, File), LogError> {
        for suffix in 0..=999u32 {
            let filename = if suffix == 0 {
                format!("gpu-observer-{safe_slot}-{stamp}.csv")
            } else {
                format!("gpu-observer-{safe_slot}-{stamp}-{suffix}.csv")
            };
            let path = self.dir.join(&filename);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((filename, path, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(LogError::Io(format!("could not create CSV file: {e}")));
                }
            }
        }
        Err(LogError::Io(
            "too many CSV files created in the same second".to_string(),
        ))
    }

    /// Writes one complete CSV row if recording is active. Never writes a
    /// partial line; stops and closes cleanly if a size cap or write error hits.
    pub fn write_frame(&mut self, frame: &ObserverFrame) {
        let Some(active) = &self.active else {
            return;
        };
        let row = format_csv_row(frame, active.started_at, self.clock.as_ref());
        let row_len = row.len() as u64;

        // Check per-file cap before writing so partial lines are never written.
        if active.bytes.saturating_add(row_len) > self.max_file_bytes {
            self.stop_with_reason(Some(format!(
                "reached file size cap ({} bytes)",
                self.max_file_bytes
            )));
            return;
        }

        // Check total folder cap, pruning oldest finished files if needed.
        let active_name = active.filename.clone();
        // Flush check isn't needed before measuring if we track exact bytes:
        // other files' sizes plus our exact tracked bytes must fit.
        match self
            .folder_other_bytes_after_prune(active.bytes.saturating_add(row_len), &active_name)
        {
            Ok(other_bytes)
                if other_bytes
                    .saturating_add(active.bytes)
                    .saturating_add(row_len)
                    > self.max_folder_bytes =>
            {
                self.stop_with_reason(Some(format!(
                    "reached folder size cap ({} bytes)",
                    self.max_folder_bytes
                )));
                return;
            }
            Err(e) => {
                self.stop_with_reason(Some(format!("write error: {e}")));
                return;
            }
            Ok(_) => {}
        }

        let Some(active) = &mut self.active else {
            return;
        };
        if let Err(e) = active.writer.write_all(row.as_bytes()) {
            self.stop_with_reason(Some(format!("write error: {e}")));
            return;
        }
        active.rows += 1;
        active.bytes = active.bytes.saturating_add(row_len);
        active.rows_since_flush += 1;
        if active.rows_since_flush >= CSV_FLUSH_EVERY_ROWS {
            if let Err(e) = active.writer.flush() {
                self.stop_with_reason(Some(format!("write error: {e}")));
                return;
            }
            active.rows_since_flush = 0;
        }
    }

    fn folder_other_bytes_after_prune(
        &self,
        active_next_bytes: u64,
        active_name: &str,
    ) -> io::Result<u64> {
        let mut other_total: u64 = 0;
        let mut prunable: Vec<(String, PathBuf, u64)> = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if !meta.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == active_name {
                continue;
            }
            let len = meta.len();
            other_total = other_total.saturating_add(len);
            if name.starts_with("gpu-observer-") && name.ends_with(".csv") {
                prunable.push((name, entry.path(), len));
            }
        }
        if other_total.saturating_add(active_next_bytes) <= self.max_folder_bytes {
            return Ok(other_total);
        }
        prunable.sort_by(|a, b| {
            let ma = fs::metadata(&a.1).and_then(|m| m.modified()).ok();
            let mb = fs::metadata(&b.1).and_then(|m| m.modified()).ok();
            ma.cmp(&mb).then_with(|| a.0.cmp(&b.0))
        });
        for (_, path, len) in prunable {
            if other_total.saturating_add(active_next_bytes) <= self.max_folder_bytes {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                other_total = other_total.saturating_sub(len);
            }
        }
        Ok(other_total)
    }

    /// Stops recording idempotently, flushing and closing the file cleanly.
    pub fn stop(&mut self) -> LoggingStatus {
        self.stop_with_reason(None)
    }

    /// Stops recording with an explicit reason (cap, error, card removal, shutdown).
    pub fn stop_with_reason(&mut self, reason: Option<String>) -> LoggingStatus {
        if let Some(mut active) = self.active.take() {
            let _ = active.writer.flush();
            drop(active.writer);
            self.last_status = LoggingStatus {
                active: false,
                filename: Some(active.filename),
                path: Some(active.path.display().to_string()),
                rows: active.rows,
                bytes: active.bytes,
                max_bytes: self.max_file_bytes,
                started_at: Some(active.started_at),
                stopped_reason: reason,
            };
        }
        self.last_status.clone()
    }
}

impl Drop for CsvLogger {
    fn drop(&mut self) {
        self.stop_with_reason(Some("shutdown".to_string()));
    }
}

// ---------------------------------------------------------------------------
// Hardware/sysfs seams for testing and production
// ---------------------------------------------------------------------------

/// Seam for the GFX12 render-node register backend (injected fake in tests).
pub trait MmrBackend: Send {
    fn open(&mut self, target: &Gfx12Target) -> Result<(), MmrError>;
    fn read_sample(&mut self) -> Result<RawGfx12Sample, MmrError>;
    /// Reads chip layout on the already-open render node (`AMDGPU_INFO_DEV_INFO`).
    /// Never opens a descriptor on its own.
    fn read_dev_info(&mut self) -> Result<ChipLayout, MmrError> {
        Err(MmrError {
            raw_os_error: Some(libc::ENOSYS),
            message: "device info not provided by backend".to_string(),
            public_message: "device info not provided by backend".to_string(),
        })
    }
    fn close(&mut self);
    fn is_open(&self) -> bool;
}

/// Real backend delegating exclusively to `src/gpu_mmr::Gfx12MmrReader`.
#[derive(Default)]
pub struct RealMmrBackend {
    reader: Option<Gfx12MmrReader>,
}

impl MmrBackend for RealMmrBackend {
    fn open(&mut self, target: &Gfx12Target) -> Result<(), MmrError> {
        self.reader = None;
        self.reader = Some(Gfx12MmrReader::open(target.clone())?);
        Ok(())
    }

    fn read_sample(&mut self) -> Result<RawGfx12Sample, MmrError> {
        match &self.reader {
            Some(r) => r.read_sample(),
            None => Err(MmrError {
                raw_os_error: Some(libc::EBADF),
                message: "render node not open".to_string(),
                public_message: "render node not open".to_string(),
            }),
        }
    }

    fn read_dev_info(&mut self) -> Result<ChipLayout, MmrError> {
        match &self.reader {
            Some(r) => r.read_dev_info(),
            None => Err(MmrError {
                raw_os_error: Some(libc::EBADF),
                message: "render node not open".to_string(),
                public_message: "render node not open".to_string(),
            }),
        }
    }

    fn close(&mut self) {
        self.reader = None;
    }

    fn is_open(&self) -> bool {
        self.reader.is_some()
    }
}

/// Metadata for one discovered GPU card under `/sys/class/drm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardInfo {
    pub slot: String,
    pub card: String,
    pub model: String,
    pub integrated: bool,
    pub device_dir: PathBuf,
    pub discovery: DiscoveryResult,
}

impl CardInfo {
    pub fn gc_version(&self) -> Option<&str> {
        match &self.discovery {
            DiscoveryResult::Supported(t) => Some(t.gc_version.as_str()),
            DiscoveryResult::Unsupported { gc_version, .. } => gc_version.as_deref(),
        }
    }

    pub fn gfx12_target(&self) -> Option<&Gfx12Target> {
        match &self.discovery {
            DiscoveryResult::Supported(t) => Some(t),
            DiscoveryResult::Unsupported { .. } => None,
        }
    }
}

/// Seam for sysfs telemetry and KFD activity reads (injected in unit tests).
pub trait SysfsBackend: Send {
    fn discover_cards(&self) -> Vec<CardInfo>;
    fn read_telemetry(&self, card: &CardInfo) -> (BoardTelemetry, Option<u32>);
    fn has_active_kfd_client(&self) -> bool;
}

/// Production sysfs reader targeting `/sys/class/drm` and `/sys/class/kfd/kfd/proc`.
pub struct LinuxSysfsBackend {
    drm_root: PathBuf,
    kfd_proc_root: PathBuf,
}

impl LinuxSysfsBackend {
    pub fn new(drm_root: PathBuf, kfd_proc_root: PathBuf) -> Self {
        LinuxSysfsBackend {
            drm_root,
            kfd_proc_root,
        }
    }

    pub fn system() -> Self {
        Self::new(
            PathBuf::from("/sys/class/drm"),
            PathBuf::from("/sys/class/kfd/kfd/proc"),
        )
    }
}

fn is_card_entry(name: &str) -> bool {
    let Some(digits) = name.strip_prefix("card") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn parse_uevent_field(text: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn read_u32_sysfs(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_u64_sysfs(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_bounded_bytes(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(128);
    file.take(limit).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn guess_model_name(pci_id: &str, slot: &str) -> String {
    match pci_id.to_ascii_lowercase().as_str() {
        "1002:7550" => "Radeon RX 9070 XT".to_string(),
        "1002:164e" => "Radeon Graphics (610M)".to_string(),
        _ if !pci_id.is_empty() => format!("AMD GPU ({pci_id})"),
        _ => format!("GPU {slot}"),
    }
}

impl SysfsBackend for LinuxSysfsBackend {
    fn discover_cards(&self) -> Vec<CardInfo> {
        let Ok(entries) = fs::read_dir(&self.drm_root) else {
            return Vec::new();
        };
        let mut cards = Vec::new();
        for entry in entries.flatten() {
            let Ok(card) = entry.file_name().into_string() else {
                continue;
            };
            if !is_card_entry(&card) {
                continue;
            }
            let device_dir = entry.path().join("device");
            let Ok(uevent) = fs::read_to_string(device_dir.join("uevent")) else {
                continue;
            };
            let Some(slot) = parse_uevent_field(&uevent, "PCI_SLOT_NAME") else {
                continue;
            };
            let pci_id = parse_uevent_field(&uevent, "PCI_ID").unwrap_or_default();
            let discovery = gpu_mmr::discover_gfx12(&device_dir);
            let integrated = !device_dir.join("mem_info_vram_vendor").exists();
            let model = guess_model_name(&pci_id, &slot);
            cards.push(CardInfo {
                slot,
                card,
                model,
                integrated,
                device_dir,
                discovery,
            });
        }
        cards.sort_by(|a, b| a.slot.cmp(&b.slot));
        cards
    }

    fn read_telemetry(&self, card: &CardInfo) -> (BoardTelemetry, Option<u32>) {
        let dir = &card.device_dir;
        let gpu_busy = read_u32_sysfs(&dir.join("gpu_busy_percent"));
        let mem_busy = read_u32_sysfs(&dir.join("mem_busy_percent"));
        let vcn_sysfs = read_u32_sysfs(&dir.join("vcn_busy_percent"));
        let vram_used = read_u64_sysfs(&dir.join("mem_info_vram_used"));
        let vram_total = read_u64_sysfs(&dir.join("mem_info_vram_total"));

        let mut tel = BoardTelemetry {
            gpu_busy_percent: gpu_busy,
            umc_busy_percent: None,
            vcn_busy_percent: vcn_sysfs,
            vram_used_bytes: vram_used,
            vram_total_bytes: vram_total,
            ..Default::default()
        };

        if let Some(bytes) = read_bounded_bytes(&dir.join("gpu_metrics"), TABLE_READ_LIMIT)
            && let TableReading::Ok(table) = gpu_table::decode(&bytes)
        {
            tel.gfxclk_mhz = table.core_clock_mhz.value;
            tel.uclk_mhz = table.memory_clock_mhz.value;
            tel.throttle_names = table.throttle.names;
            tel.throttle_raw = table
                .throttle
                .indep
                .or_else(|| table.throttle.raw32.map(u64::from));
            if let Some(v) = table.v1_3 {
                tel.umc_busy_percent = v.average_umc_activity.map(u32::from);
                if let Some(mm) = v.average_mm_activity {
                    tel.vcn_busy_percent = Some(u32::from(mm));
                }
                tel.socclk_mhz = v.current_socclk_mhz;
                tel.vclk0_mhz = v.current_vclk0_mhz;
                tel.dclk0_mhz = v.current_dclk0_mhz;
                tel.reported_power_w = v.average_socket_power_w;
                tel.energy_accumulator = v.energy_accumulator;
                tel.temp_edge_c = v.temp_edge_c;
                tel.temp_hotspot_c = v.temp_hotspot_c;
                tel.temp_mem_c = v.temp_mem_c;
                tel.temp_vrgfx_c = v.temp_vrgfx_c;
                tel.temp_vrsoc_c = v.temp_vrsoc_c;
                tel.temp_vrmem_c = v.temp_vrmem_c;
                tel.voltage_gfx_mv = v.voltage_gfx_mv;
                tel.voltage_soc_mv = v.voltage_soc_mv;
                tel.voltage_mem_mv = v.voltage_mem_mv;
                tel.fan_rpm = v.current_fan_speed_rpm;
                tel.pcie_width = v.pcie_link_width;
                tel.pcie_speed_gts = v.pcie_speed_gts();
            }
        }
        (tel, mem_busy)
    }

    fn has_active_kfd_client(&self) -> bool {
        let Ok(entries) = fs::read_dir(&self.kfd_proc_root) else {
            return false;
        };
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        })
    }
}

/// Clock seam for deterministic testing of the observer engine.
pub trait ObserverClock: Send + Sync {
    fn now_ms(&self) -> Millis;
    fn sleep_ms(&self, ms: u64);
}

pub struct SystemObserverClock;

impl ObserverClock for SystemObserverClock {
    fn now_ms(&self) -> Millis {
        now_millis()
    }

    fn sleep_ms(&self, ms: u64) {
        thread::sleep(Duration::from_millis(ms));
    }
}

// ---------------------------------------------------------------------------
// Core ObserverEngine (synchronous, testable) + GpuObserver (threaded handle)
// ---------------------------------------------------------------------------

/// Core state machine + ring buffer + CSV logger driven either synchronously
/// in unit tests or by [`GpuObserver`]'s dedicated 100 ms thread.
pub struct ObserverEngine {
    sysfs: Box<dyn SysfsBackend>,
    mmr: Box<dyn MmrBackend>,
    clock: Arc<dyn ObserverClock>,
    gate: GfxOffGate,
    logger: CsvLogger,
    mmr_samples_per_frame: u32,
    mmr_inner_interval_ms: u64,

    selected_slot: Option<String>,
    active_card: Option<CardInfo>,
    chip_layout: Option<ChipLayout>,
    viewer_lease_until_ms: Option<Millis>,
    fdinfo_active_slots: HashSet<String>,
    last_kfd_check_ms: Option<Millis>,
    cached_kfd_active: bool,
    last_error: Option<MmrError>,

    next_seq: u64,
    ring: VecDeque<ObserverFrame>,

    mode_requests: Arc<AtomicU64>,
    applied_mode_requests: u64,
}

impl ObserverEngine {
    pub fn new(
        sysfs: Box<dyn SysfsBackend>,
        mmr: Box<dyn MmrBackend>,
        clock: Arc<dyn ObserverClock>,
        logger: CsvLogger,
    ) -> Self {
        ObserverEngine {
            sysfs,
            mmr,
            clock,
            gate: GfxOffGate::new(),
            logger,
            mmr_samples_per_frame: MMR_SAMPLES_PER_FRAME,
            mmr_inner_interval_ms: MMR_INNER_INTERVAL_MS,
            selected_slot: None,
            active_card: None,
            chip_layout: None,
            viewer_lease_until_ms: None,
            fdinfo_active_slots: HashSet::new(),
            last_kfd_check_ms: None,
            cached_kfd_active: false,
            last_error: None,
            next_seq: 1,
            ring: VecDeque::with_capacity(RING_CAPACITY),
            mode_requests: Arc::new(AtomicU64::new(0)),
            applied_mode_requests: 0,
        }
    }

    /// True while a mode or card request has arrived that this engine has not
    /// applied yet; the gate's decision is then based on a stale mode.
    fn mode_request_pending(&self) -> bool {
        self.mode_requests.load(Ordering::SeqCst) != self.applied_mode_requests
    }

    pub fn mode(&self) -> ObserverMode {
        self.gate.mode()
    }

    pub fn set_mode(&mut self, mode: ObserverMode, slot: Option<String>) {
        if let Some(s) = slot {
            self.switch_slot(s);
        }
        self.gate.set_mode(mode);
        if mode == ObserverMode::Off {
            self.mmr.close();
        }
    }

    pub fn update_fdinfo_activity(&mut self, active_slots: HashSet<String>) {
        self.fdinfo_active_slots = active_slots;
    }

    pub fn touch_viewer(&mut self, slot: Option<&str>, now_ms: Millis) {
        if let Some(s) = slot {
            self.switch_slot(s.to_string());
        }
        self.viewer_lease_until_ms = Some(now_ms.saturating_add(VIEWER_LEASE_MS));
    }

    fn switch_slot(&mut self, slot: String) {
        if self.selected_slot.as_deref() == Some(slot.as_str()) {
            return;
        }
        self.selected_slot = Some(slot);
        self.active_card = None;
        self.chip_layout = None;
        self.mmr.close();
        self.ring.clear();
        self.last_error = None;
    }

    pub fn viewer_active(&self, now_ms: Millis) -> bool {
        self.viewer_lease_until_ms
            .is_some_and(|until| now_ms < until)
    }

    pub fn is_sampling_needed(&self, now_ms: Millis) -> bool {
        self.viewer_active(now_ms) || self.logger.is_active()
    }

    pub fn start_logging(
        &mut self,
        slot: Option<String>,
        now_ms: Millis,
    ) -> Result<LoggingStatus, LogError> {
        if let Some(s) = slot {
            self.switch_slot(s);
        }
        self.refresh_active_card();
        let target_slot = self
            .active_card
            .as_ref()
            .map(|c| c.slot.clone())
            .or_else(|| self.selected_slot.clone())
            .ok_or_else(|| LogError::Io("no GPU card available to record".to_string()))?;
        self.logger.start(&target_slot, now_ms)
    }

    pub fn stop_logging(&mut self) -> LoggingStatus {
        self.logger.stop()
    }

    pub fn logging_status(&self) -> LoggingStatus {
        self.logger.status()
    }

    pub fn shutdown(&mut self) {
        self.mmr.close();
        self.logger.stop_with_reason(Some("shutdown".to_string()));
    }

    fn refresh_active_card(&mut self) -> bool {
        let mut disappeared = false;
        let cards = self.sysfs.discover_cards();
        let chosen = if let Some(wanted) = &self.selected_slot {
            cards.into_iter().find(|c| c.slot == *wanted)
        } else {
            // Default to discrete GFX12 card, else first discrete card, else first card.
            cards
                .iter()
                .find(|c| !c.integrated && c.gfx12_target().is_some())
                .or_else(|| cards.iter().find(|c| !c.integrated))
                .or_else(|| cards.first())
                .cloned()
        };
        if let Some(ref c) = chosen {
            if self.active_card.as_ref().map(|a| &a.slot) != Some(&c.slot) {
                self.mmr.close();
                self.chip_layout = None;
                self.last_error = None;
            }
            self.selected_slot = Some(c.slot.clone());
        } else if self.active_card.is_some() {
            // Card disappeared: close FD and stop any active recording cleanly.
            self.mmr.close();
            self.chip_layout = None;
            disappeared = true;
            if self.logger.is_active() {
                self.logger
                    .stop_with_reason(Some("GPU card disappeared".to_string()));
            }
        }
        self.active_card = chosen;
        disappeared
    }

    /// Runs one 100 ms sampling tick (or closes the FD when idle/inactive).
    /// Returns `Some(frame)` when a frame was produced, `None` when inactive.
    pub fn tick(&mut self, sleep_between_mmr: bool) -> Option<ObserverFrame> {
        let logging_active = self.logger.is_active();
        let (frame, _) = self.tick_inner(sleep_between_mmr, logging_active, true);
        frame
    }

    fn tick_inner(
        &mut self,
        sleep_between_mmr: bool,
        logging_active: bool,
        write_internal_log: bool,
    ) -> (Option<ObserverFrame>, bool) {
        let now_ms = self.clock.now_ms();
        let viewer_active = self.viewer_active(now_ms);

        if !viewer_active && !logging_active {
            // Still advance the gate so the 15-minute ForceOn timer and FD close run.
            let action = self.gate.step(GateInput {
                now_ms,
                viewer_active: false,
                logging_active: false,
                is_gfx12: self
                    .active_card
                    .as_ref()
                    .is_some_and(|c| c.gfx12_target().is_some()),
                activity: ActivitySignals::default(),
            });
            if matches!(action, GateAction::Close) || self.mmr.is_open() {
                self.mmr.close();
            }
            return (None, false);
        }

        let disappeared = self.refresh_active_card();
        let Some(card) = self.active_card.clone() else {
            self.mmr.close();
            return (None, disappeared);
        };

        // Refresh KFD check at most every 2 seconds (no 10 Hz directory spam).
        let kfd_due = self
            .last_kfd_check_ms
            .is_none_or(|prev| now_ms.saturating_sub(prev) >= KFD_REFRESH_INTERVAL_MS);
        if kfd_due {
            self.cached_kfd_active = self.sysfs.has_active_kfd_client();
            self.last_kfd_check_ms = Some(now_ms);
        }

        let (telemetry, mem_busy) = self.sysfs.read_telemetry(&card);
        let activity = ActivitySignals {
            gpu_busy_percent: telemetry.gpu_busy_percent,
            mem_busy_percent: mem_busy.or(telemetry.umc_busy_percent),
            drm_client_active: self.fdinfo_active_slots.contains(&card.slot),
            kfd_client_active: self.cached_kfd_active,
        };

        let target = card.gfx12_target().cloned();
        let action = self.gate.step(GateInput {
            now_ms,
            viewer_active,
            logging_active,
            is_gfx12: target.is_some(),
            activity,
        });

        match action {
            GateAction::Open if self.mode_request_pending() => {
                self.gate.mark_closed();
                self.mmr.close();
            }
            GateAction::Open => {
                if let Some(ref t) = target {
                    match self.mmr.open(t) {
                        Ok(()) => {
                            self.last_error = None;
                            // Query read-only chip layout once while the render node is open anyway.
                            if self.chip_layout.is_none()
                                && let Ok(layout) = self.mmr.read_dev_info()
                            {
                                self.chip_layout = Some(layout);
                            }
                        }
                        Err(err) => {
                            self.mmr.close();
                            self.gate.record_error(now_ms);
                            self.last_error = Some(err);
                        }
                    }
                }
            }
            GateAction::Close => {
                self.mmr.close();
            }
            GateAction::StayClosed => {
                if self.mmr.is_open() {
                    self.mmr.close();
                }
            }
            GateAction::StayOpen => {}
        }

        let mmr_outcome = if let Some(err) = self
            .last_error
            .clone()
            .filter(|_| self.gate.in_backoff(now_ms))
        {
            MmrTickOutcome {
                state: MmrState::Error,
                note: Some(err.message),
                public_note: Some(err.public_message),
                samples: 0,
                units: None,
                se: None,
            }
        } else if target.is_none() {
            let reason = match &card.discovery {
                DiscoveryResult::Unsupported { reason, .. } => reason.clone(),
                DiscoveryResult::Supported(_) => unreachable!(),
            };
            MmrTickOutcome {
                state: MmrState::Unsupported,
                note: Some(reason.clone()),
                public_note: Some(reason),
                samples: 0,
                units: None,
                se: None,
            }
        } else if self.gate.state() == GateState::Open && self.mmr.is_open() {
            self.sample_mmr_window(now_ms, sleep_between_mmr)
        } else {
            let note = match self.gate.mode() {
                ObserverMode::Off => "Register polling is off (sysfs only).".to_string(),
                ObserverMode::Auto => {
                    "GPU idle; render node closed to preserve GFXOFF.".to_string()
                }
                ObserverMode::ForceOn => "Register polling paused.".to_string(),
            };
            MmrTickOutcome {
                state: MmrState::IdleGated,
                note: Some(note.clone()),
                public_note: Some(note),
                samples: 0,
                units: None,
                se: None,
            }
        };

        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let frame = ObserverFrame {
            seq,
            t: self.clock.now_ms(),
            mmr_state: mmr_outcome.state,
            mmr_note: mmr_outcome.note,
            public_mmr_note: mmr_outcome.public_note,
            mmr_samples: mmr_outcome.samples,
            units: mmr_outcome.units,
            se: mmr_outcome.se,
            telemetry,
            counter_csv: None,
        };

        if self.ring.len() == RING_CAPACITY {
            self.ring.pop_front();
        }
        self.ring.push_back(frame.clone());
        if write_internal_log {
            self.logger.write_frame(&frame);
        }
        (Some(frame), false)
    }

    fn sample_mmr_window(&mut self, now_ms: Millis, sleep_between_mmr: bool) -> MmrTickOutcome {
        let mut acc = WindowAccumulator::default();
        for i in 0..self.mmr_samples_per_frame {
            match self.mmr.read_sample() {
                Ok(raw) => acc.push(&raw),
                Err(err) => {
                    self.mmr.close();
                    self.gate.record_error(now_ms);
                    self.last_error = Some(err.clone());
                    return MmrTickOutcome {
                        state: MmrState::Error,
                        note: Some(err.message),
                        public_note: Some(err.public_message),
                        samples: 0,
                        units: None,
                        se: None,
                    };
                }
            }
            if sleep_between_mmr && i + 1 < self.mmr_samples_per_frame {
                self.clock.sleep_ms(self.mmr_inner_interval_ms);
            }
        }
        match acc.finish() {
            Some((units, se)) => MmrTickOutcome {
                state: MmrState::Active,
                note: None,
                public_note: None,
                samples: acc.samples(),
                units: Some(units),
                se: Some(se),
            },
            None => MmrTickOutcome {
                state: MmrState::Error,
                note: Some("no MMR samples collected".to_string()),
                public_note: Some("no MMR samples collected".to_string()),
                samples: 0,
                units: None,
                se: None,
            },
        }
    }

    /// Builds a `GET /api/gpu/live` response from the ring buffer.
    pub fn build_live_response(
        &self,
        after: Option<u64>,
        controllable: bool,
        now_ms: Millis,
    ) -> LiveResponse {
        let raw_frames: Vec<ObserverFrame> = match after {
            Some(seq) => {
                let newer: Vec<ObserverFrame> =
                    self.ring.iter().filter(|f| f.seq > seq).cloned().collect();
                if newer.len() > MAX_FRAMES_PER_POLL {
                    newer[newer.len() - MAX_FRAMES_PER_POLL..].to_vec()
                } else {
                    newer
                }
            }
            None => self.ring.back().cloned().into_iter().collect(),
        };
        let frames = if controllable {
            raw_frames
        } else {
            raw_frames
                .into_iter()
                .map(|f| f.sanitized_for_remote())
                .collect()
        };
        let logging = if controllable {
            self.logger.status()
        } else {
            self.logger.status().sanitized_for_remote()
        };
        LiveResponse {
            schema_version: OBSERVER_SCHEMA_VERSION,
            server_time: now_ms,
            slot: self.active_card.as_ref().map(|c| c.slot.clone()),
            card: self.active_card.as_ref().map(|c| c.card.clone()),
            model: self.active_card.as_ref().map(|c| c.model.clone()),
            gc_version: self
                .active_card
                .as_ref()
                .and_then(|c| c.gc_version().map(str::to_string)),
            mmr_supported: self
                .active_card
                .as_ref()
                .is_some_and(|c| c.gfx12_target().is_some()),
            chip_layout: self.chip_layout,
            mode: self.gate.mode(),
            controllable,
            sample_period_ms: SAMPLE_PERIOD_MS,
            mmr_samples_per_frame: self.mmr_samples_per_frame,
            matrix_note: MATRIX_NOTE,
            logging,
            frames,
        }
    }
}

struct MmrTickOutcome {
    state: MmrState,
    note: Option<String>,
    public_note: Option<String>,
    samples: u32,
    units: Option<UnitPercentages>,
    se: Option<[SePercentages; 4]>,
}

#[derive(Debug, Clone)]
struct PublishedCard {
    slot: String,
    card: String,
    model: String,
    gc_version: Option<String>,
    mmr_supported: bool,
}

impl From<&CardInfo> for PublishedCard {
    fn from(card: &CardInfo) -> Self {
        PublishedCard {
            slot: card.slot.clone(),
            card: card.card.clone(),
            model: card.model.clone(),
            gc_version: card.gc_version().map(str::to_string),
            mmr_supported: card.gfx12_target().is_some(),
        }
    }
}

/// Fast-path state shared between HTTP handlers and the 100 ms worker thread.
///
/// The worker owns [`ObserverEngine`] privately so it never holds this mutex
/// during the 100 ms MMR sampling loop; every HTTP request completes in
/// microseconds without waiting for a register window to finish.
struct SharedState {
    clock: Arc<dyn ObserverClock>,
    active_card: Option<PublishedCard>,
    chip_layout: Option<ChipLayout>,
    selected_slot: Option<String>,
    mode: ObserverMode,
    mmr_samples_per_frame: u32,
    ring: VecDeque<ObserverFrame>,

    viewer_lease_until_ms: Option<Millis>,
    fdinfo_active_slots: HashSet<String>,
    pending_mode: Option<(ObserverMode, Option<String>)>,
    pending_slot: Option<String>,
    discover_requested: bool,
    discover_generation: u64,

    logger: CsvLogger,
    counter_csv_provider: Option<CounterCsvProvider>,
    shutdown: bool,
    /// Bumped under the lock on every mode or card request; the engine reads
    /// it without the lock to avoid opening the render node on a stale mode.
    mode_requests: Arc<AtomicU64>,
}

impl SharedState {
    fn switch_slot(&mut self, slot: String) {
        if self.selected_slot.as_deref() == Some(slot.as_str()) {
            return;
        }
        // A CSV file names one card and has no slot column, so a recording
        // must end before any frame from another card can reach it.
        if self.logger.is_active() {
            self.logger
                .stop_with_reason(Some("GPU slot changed".to_string()));
        }
        self.selected_slot = Some(slot.clone());
        self.pending_slot = Some(slot);
        self.active_card = None;
        self.chip_layout = None;
        self.ring.clear();
        self.mode_requests.fetch_add(1, Ordering::SeqCst);
    }

    fn viewer_active(&self, now_ms: Millis) -> bool {
        self.viewer_lease_until_ms
            .is_some_and(|until| now_ms < until)
    }

    fn is_sampling_needed(&self, now_ms: Millis) -> bool {
        self.viewer_active(now_ms) || self.logger.is_active()
    }

    fn build_live_response(
        &self,
        after: Option<u64>,
        controllable: bool,
        now_ms: Millis,
    ) -> LiveResponse {
        let raw_frames: Vec<ObserverFrame> = match after {
            Some(seq) => {
                let newer: Vec<ObserverFrame> =
                    self.ring.iter().filter(|f| f.seq > seq).cloned().collect();
                if newer.len() > MAX_FRAMES_PER_POLL {
                    newer[newer.len() - MAX_FRAMES_PER_POLL..].to_vec()
                } else {
                    newer
                }
            }
            None => self.ring.back().cloned().into_iter().collect(),
        };
        let frames = if controllable {
            raw_frames
        } else {
            raw_frames
                .into_iter()
                .map(|f| f.sanitized_for_remote())
                .collect()
        };
        let logging = if controllable {
            self.logger.status()
        } else {
            self.logger.status().sanitized_for_remote()
        };
        LiveResponse {
            schema_version: OBSERVER_SCHEMA_VERSION,
            server_time: now_ms,
            slot: self.active_card.as_ref().map(|c| c.slot.clone()),
            card: self.active_card.as_ref().map(|c| c.card.clone()),
            model: self.active_card.as_ref().map(|c| c.model.clone()),
            gc_version: self.active_card.as_ref().and_then(|c| c.gc_version.clone()),
            mmr_supported: self.active_card.as_ref().is_some_and(|c| c.mmr_supported),
            chip_layout: self.chip_layout,
            mode: self.mode,
            controllable,
            sample_period_ms: SAMPLE_PERIOD_MS,
            mmr_samples_per_frame: self.mmr_samples_per_frame,
            matrix_note: MATRIX_NOTE,
            logging,
            frames,
        }
    }
}

/// Thread-safe handle to the on-demand 100 ms GPU observer worker.
pub struct GpuObserver {
    shared: Arc<(Mutex<SharedState>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
    process_tracker: Mutex<ProcessTracker>,
}

impl GpuObserver {
    /// Starts the background observer thread in its dormant state (zero CPU,
    /// zero sysfs reads, zero open `/dev/dri` FDs until a viewer or log starts).
    pub fn spawn(log_dir: PathBuf) -> io::Result<Self> {
        Self::spawn_with_backends(
            Box::new(LinuxSysfsBackend::system()),
            Box::new(RealMmrBackend::default()),
            Arc::new(SystemObserverClock),
            CsvLogger::new(log_dir),
            SAMPLE_PERIOD_MS,
        )
    }

    pub fn spawn_with_backends(
        sysfs: Box<dyn SysfsBackend>,
        mmr: Box<dyn MmrBackend>,
        clock: Arc<dyn ObserverClock>,
        logger: CsvLogger,
        frame_period_ms: u64,
    ) -> io::Result<Self> {
        let dummy_logger = CsvLogger::new(PathBuf::from("/nonexistent/unused"));
        let engine = ObserverEngine::new(sysfs, mmr, clock.clone(), dummy_logger);
        let mode_requests = Arc::clone(&engine.mode_requests);
        let shared = Arc::new((
            Mutex::new(SharedState {
                clock: clock.clone(),
                active_card: None,
                chip_layout: None,
                selected_slot: None,
                mode: ObserverMode::Auto,
                mmr_samples_per_frame: engine.mmr_samples_per_frame,
                ring: VecDeque::with_capacity(RING_CAPACITY),
                viewer_lease_until_ms: None,
                fdinfo_active_slots: HashSet::new(),
                pending_mode: None,
                pending_slot: None,
                discover_requested: false,
                discover_generation: 0,
                logger,
                counter_csv_provider: None,
                shutdown: false,
                mode_requests,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("gpu-observer".to_string())
            .spawn(move || worker_loop(engine, worker_shared, clock, frame_period_ms))?;
        Ok(GpuObserver {
            shared,
            worker: Mutex::new(Some(handle)),
            process_tracker: Mutex::new(ProcessTracker::new()),
        })
    }

    /// Refreshes the 3-second viewer lease, wakes the worker, and returns the
    /// current live response without blocking on any active 100 ms MMR window.
    pub fn get_live(
        &self,
        slot: Option<&str>,
        after: Option<u64>,
        controllable: bool,
    ) -> LiveResponse {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let now_ms = guard.clock.now_ms();
        // Only POST /api/gpu/log may stop a recording (spec), so a read keeps
        // the recording's card instead of switching to the requested one.
        if let Some(s) = slot
            && !guard.logger.is_active()
        {
            guard.switch_slot(s.to_string());
        }
        guard.viewer_lease_until_ms = Some(now_ms.saturating_add(VIEWER_LEASE_MS));
        cvar.notify_all();
        guard.build_live_response(after, controllable, now_ms)
    }

    pub fn set_mode(&self, mode: ObserverMode, slot: Option<String>) -> ObserverMode {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref s) = slot {
            guard.switch_slot(s.clone());
        }
        guard.mode = mode;
        guard.pending_mode = Some((mode, slot));
        guard.mode_requests.fetch_add(1, Ordering::SeqCst);
        cvar.notify_all();
        guard.mode
    }

    pub fn set_mode_state(&self, mode: ObserverMode, slot: Option<String>) -> ObserverControlState {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref s) = slot {
            guard.switch_slot(s.clone());
        }
        guard.mode = mode;
        guard.pending_mode = Some((mode, slot));
        guard.mode_requests.fetch_add(1, Ordering::SeqCst);
        cvar.notify_all();
        ObserverControlState {
            mode: guard.mode,
            slot: guard
                .active_card
                .as_ref()
                .map(|c| c.slot.clone())
                .or_else(|| guard.selected_slot.clone()),
            controllable: true,
        }
    }

    pub fn start_logging(&self, slot: Option<String>) -> Result<LoggingStatus, LogError> {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.logger.is_active() {
            return Err(LogError::AlreadyRecording);
        }
        if let Some(s) = slot {
            guard.switch_slot(s);
        }
        // If no viewer has woken the worker yet, ask the worker to discover
        // the default card once so the filename carries the real PCI slot.
        if guard.active_card.is_none() && guard.selected_slot.is_none() && !guard.shutdown {
            let generation = guard.discover_generation;
            guard.discover_requested = true;
            cvar.notify_all();
            let (g, _) = cvar
                .wait_timeout_while(guard, Duration::from_millis(500), |s| {
                    !s.shutdown && s.discover_generation == generation
                })
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
        if guard.shutdown {
            return Err(LogError::Io(
                "the GPU observer is shutting down".to_string(),
            ));
        }
        let target_slot = guard
            .active_card
            .as_ref()
            .map(|c| c.slot.clone())
            .or_else(|| guard.selected_slot.clone())
            .ok_or_else(|| LogError::Io("no GPU card available to record".to_string()))?;
        let now_ms = guard.clock.now_ms();
        let status = guard.logger.start(&target_slot, now_ms)?;
        cvar.notify_all();
        Ok(status)
    }

    pub fn stop_logging(&self) -> LoggingStatus {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let status = guard.logger.stop();
        cvar.notify_all();
        status
    }

    pub fn update_fdinfo_activity(&self, active_slots: HashSet<String>) {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.fdinfo_active_slots = active_slots;
    }

    /// Registers an optional provider supplying trailing CSV counter values on each recorded frame.
    pub fn set_counter_csv_provider(&self, provider: CounterCsvProvider) {
        let (lock, _) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.counter_csv_provider = Some(provider);
    }

    /// Returns the current observer mode without extending the viewer lease.
    pub fn mode(&self) -> ObserverMode {
        let (lock, _) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).mode
    }

    /// Returns the current CSV logging status without extending the viewer lease.
    pub fn logging_status(&self) -> LoggingStatus {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .logger
            .status()
    }

    /// Returns the cached chip layout queried via `AMDGPU_INFO_DEV_INFO` when
    /// the render node was open, or `None` if it has not been opened yet.
    pub fn chip_layout(&self) -> Option<ChipLayout> {
        let (lock, _) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).chip_layout
    }

    /// Scans `/proc` for programs using the currently selected GPU slot, computes
    /// per-process graphics/compute percentages against the previous call, and
    /// feeds the active-program signal back into the GFXOFF gate.
    pub fn list_programs(&self) -> Result<Vec<GpuProcess>, String> {
        self.list_programs_from(Path::new("/proc"))
    }

    /// Same as [`Self::list_programs`], reading from an injected procfs root.
    pub fn list_programs_from(&self, proc_root: &Path) -> Result<Vec<GpuProcess>, String> {
        let (slot, now_ms) = {
            let (lock, _) = &*self.shared;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let slot = guard
                .active_card
                .as_ref()
                .map(|c| c.slot.clone())
                .or_else(|| guard.selected_slot.clone());
            (slot, guard.clock.now_ms())
        };
        let Some(slot) = slot else {
            return Ok(Vec::new());
        };
        let processes = {
            let mut tracker = self
                .process_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            tracker.sample_slot(proc_root, &slot, now_ms)?
        };
        let mut by_slot = std::collections::HashMap::with_capacity(1);
        by_slot.insert(slot, processes.clone());
        let active = fdinfo::active_slots(&by_slot, ACTIVE_BUSY_THRESHOLD as f64);
        self.update_fdinfo_activity(active);
        Ok(processes)
    }

    /// Cleanly stops the worker thread, closes any open render-node FD, and
    /// flushes/closes any active CSV log.
    pub fn shutdown(&self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            guard.logger.stop_with_reason(Some("shutdown".to_string()));
            cvar.notify_all();
        }
        if let Ok(mut slot) = self.worker.lock()
            && let Some(handle) = slot.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for GpuObserver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(
    mut engine: ObserverEngine,
    shared: Arc<(Mutex<SharedState>, Condvar)>,
    clock: Arc<dyn ObserverClock>,
    frame_period_ms: u64,
) {
    let (lock, cvar) = &*shared;
    loop {
        let start_ms = clock.now_ms();
        let (logging_active, sampling_needed, discover_only) = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                engine.shutdown();
                return;
            }
            if let Some(slot) = guard.pending_slot.take() {
                engine.switch_slot(slot);
            }
            if let Some((mode, slot)) = guard.pending_mode.take() {
                engine.set_mode(mode, slot);
            }
            engine.applied_mode_requests = guard.mode_requests.load(Ordering::SeqCst);
            engine.viewer_lease_until_ms = guard.viewer_lease_until_ms;
            engine.fdinfo_active_slots = guard.fdinfo_active_slots.clone();
            let discover = guard.discover_requested;
            guard.discover_requested = false;
            (
                guard.logger.is_active(),
                guard.is_sampling_needed(start_ms),
                discover,
            )
        };

        if discover_only && !sampling_needed {
            let _ = engine.refresh_active_card();
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_card = engine.active_card.as_ref().map(PublishedCard::from);
            guard.selected_slot = engine.selected_slot.clone();
            guard.discover_generation = guard.discover_generation.saturating_add(1);
            cvar.notify_all();
            continue;
        }

        if !sampling_needed {
            // Step once while dormant (no lock held) to close any lingering FD and run auto-revert.
            let _ = engine.tick_inner(false, false, false);
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            // Propagate ForceOn 15-minute auto-revert back to shared state.
            if guard.pending_mode.is_none() {
                guard.mode = engine.mode();
            }
            if guard.shutdown {
                engine.shutdown();
                return;
            }
            if guard.is_sampling_needed(clock.now_ms()) || guard.discover_requested {
                continue;
            }
            if engine.mode() == ObserverMode::ForceOn {
                let _ = cvar.wait_timeout(guard, Duration::from_secs(30));
            } else {
                while !guard.shutdown
                    && !guard.discover_requested
                    && !guard.is_sampling_needed(clock.now_ms())
                {
                    guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
            continue;
        }

        // Run the 100 ms sampling tick completely outside the mutex so HTTP
        // routes never block behind the 50 x 2 ms MMR register loop.
        let (mut frame, disappeared) = engine.tick_inner(true, logging_active, false);

        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if guard.pending_mode.is_none() {
                guard.mode = engine.mode();
            }
            if guard.pending_slot.is_none() {
                guard.active_card = engine.active_card.as_ref().map(PublishedCard::from);
                guard.chip_layout = engine.chip_layout;
                guard.selected_slot = engine.selected_slot.clone();
                if let Some(ref mut f) = frame {
                    if let (Some(provider), Some(card)) = (
                        guard.counter_csv_provider.as_ref(),
                        guard.active_card.as_ref(),
                    ) {
                        f.counter_csv = provider(&card.slot, &f.telemetry, f.t);
                    }
                    if guard.ring.len() == RING_CAPACITY {
                        guard.ring.pop_front();
                    }
                    guard.ring.push_back(f.clone());
                    guard.logger.write_frame(f);
                }
            }
            if disappeared && guard.logger.is_active() {
                guard
                    .logger
                    .stop_with_reason(Some("GPU card disappeared".to_string()));
            }
            if discover_only {
                guard.discover_generation = guard.discover_generation.saturating_add(1);
                cvar.notify_all();
            }
        }

        let elapsed = clock.now_ms().saturating_sub(start_ms);
        if elapsed < frame_period_ms {
            let remaining = Duration::from_millis(frame_period_ms - elapsed);
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.shutdown && guard.pending_mode.is_none() && guard.pending_slot.is_none() {
                let _ = cvar.wait_timeout(guard, remaining);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Control state and slot validation
// ---------------------------------------------------------------------------

/// Reply returned after changing the observer mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObserverControlState {
    pub mode: ObserverMode,
    pub slot: Option<String>,
    pub controllable: bool,
}

/// Validates a PCI slot parameter (e.g. `0000:03:00.0`).
pub fn is_valid_slot(slot: &str) -> bool {
    if slot.is_empty() || slot.len() > 32 || slot.contains("..") {
        return false;
    }
    let bytes = slot.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::fixed_offset;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    struct ScriptedClock {
        now_ms: AtomicU64,
    }

    impl ScriptedClock {
        fn new(start: Millis) -> Arc<Self> {
            Arc::new(ScriptedClock {
                now_ms: AtomicU64::new(start),
            })
        }

        fn advance(&self, delta_ms: u64) {
            self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }

        fn set(&self, ms: Millis) {
            self.now_ms.store(ms, Ordering::SeqCst);
        }
    }

    impl ObserverClock for ScriptedClock {
        fn now_ms(&self) -> Millis {
            self.now_ms.load(Ordering::SeqCst)
        }

        fn sleep_ms(&self, ms: u64) {
            self.advance(ms);
        }
    }

    #[derive(Clone, Default)]
    struct FakeMmrCounts {
        opens: Arc<AtomicUsize>,
        reads: Arc<AtomicUsize>,
        dev_info_reads: Arc<AtomicUsize>,
        closes: Arc<AtomicUsize>,
        is_open: Arc<Mutex<bool>>,
        fail_open: Arc<Mutex<Option<MmrError>>>,
        fail_read: Arc<Mutex<Option<MmrError>>>,
        sample: Arc<Mutex<RawGfx12Sample>>,
        dev_info: Arc<Mutex<Option<ChipLayout>>>,
    }

    struct FakeMmrBackend {
        counts: FakeMmrCounts,
    }

    impl FakeMmrBackend {
        fn new() -> (Self, FakeMmrCounts) {
            let counts = FakeMmrCounts::default();
            (
                FakeMmrBackend {
                    counts: counts.clone(),
                },
                counts,
            )
        }
    }

    impl MmrBackend for FakeMmrBackend {
        fn open(&mut self, _target: &Gfx12Target) -> Result<(), MmrError> {
            self.counts.opens.fetch_add(1, Ordering::SeqCst);
            if let Some(err) = self.counts.fail_open.lock().unwrap().clone() {
                return Err(err);
            }
            *self.counts.is_open.lock().unwrap() = true;
            Ok(())
        }

        fn read_sample(&mut self) -> Result<RawGfx12Sample, MmrError> {
            self.counts.reads.fetch_add(1, Ordering::SeqCst);
            if let Some(err) = self.counts.fail_read.lock().unwrap().clone() {
                return Err(err);
            }
            Ok(*self.counts.sample.lock().unwrap())
        }

        fn read_dev_info(&mut self) -> Result<ChipLayout, MmrError> {
            self.counts.dev_info_reads.fetch_add(1, Ordering::SeqCst);
            assert!(
                *self.counts.is_open.lock().unwrap(),
                "DEV_INFO must only be queried while the render node is open"
            );
            self.counts
                .dev_info
                .lock()
                .unwrap()
                .ok_or_else(|| MmrError {
                    raw_os_error: Some(libc::ENOSYS),
                    message: "no fixture dev_info".to_string(),
                    public_message: "no fixture dev_info".to_string(),
                })
        }

        fn close(&mut self) {
            let mut open = self.counts.is_open.lock().unwrap();
            if *open {
                *open = false;
                self.counts.closes.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn is_open(&self) -> bool {
            *self.counts.is_open.lock().unwrap()
        }
    }

    #[derive(Clone)]
    struct FakeSysfsState {
        cards: Arc<Mutex<Vec<CardInfo>>>,
        telemetry: Arc<Mutex<BoardTelemetry>>,
        mem_busy: Arc<Mutex<Option<u32>>>,
        kfd_active: Arc<Mutex<bool>>,
    }

    struct FakeSysfsBackend {
        state: FakeSysfsState,
    }

    impl FakeSysfsBackend {
        fn gfx12() -> (Self, FakeSysfsState) {
            let card = CardInfo {
                slot: "0000:03:00.0".to_string(),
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
            };
            let state = FakeSysfsState {
                cards: Arc::new(Mutex::new(vec![card])),
                telemetry: Arc::new(Mutex::new(BoardTelemetry {
                    gpu_busy_percent: Some(0),
                    gfxclk_mhz: Some(21),
                    uclk_mhz: Some(456),
                    reported_power_w: Some(22),
                    ..Default::default()
                })),
                mem_busy: Arc::new(Mutex::new(Some(0))),
                kfd_active: Arc::new(Mutex::new(false)),
            };
            (
                FakeSysfsBackend {
                    state: state.clone(),
                },
                state,
            )
        }
    }

    impl SysfsBackend for FakeSysfsBackend {
        fn discover_cards(&self) -> Vec<CardInfo> {
            self.state.cards.lock().unwrap().clone()
        }

        fn read_telemetry(&self, _card: &CardInfo) -> (BoardTelemetry, Option<u32>) {
            (
                self.state.telemetry.lock().unwrap().clone(),
                *self.state.mem_busy.lock().unwrap(),
            )
        }

        fn has_active_kfd_client(&self) -> bool {
            *self.state.kfd_active.lock().unwrap()
        }
    }

    fn scratch_dir(label: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("home-server-dashboard-scratch")
            .join("test-gpu-observer")
            .join(format!("{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // -----------------------------------------------------------------------
    // 1. Pure GFXOFF gate state machine tests (scripted clock)
    // -----------------------------------------------------------------------

    #[test]
    fn gate_never_opens_while_idle_in_auto_or_off_mode() {
        let mut gate = GfxOffGate::new();
        for tick in 0..50u64 {
            let action = gate.step(GateInput {
                now_ms: tick * 100,
                viewer_active: tick >= 25,
                logging_active: false,
                is_gfx12: true,
                activity: ActivitySignals {
                    gpu_busy_percent: Some(4), // below 5% idle threshold
                    mem_busy_percent: Some(3),
                    drm_client_active: false,
                    kfd_client_active: false,
                },
            });
            assert_eq!(action, GateAction::StayClosed);
            assert_eq!(gate.state(), GateState::Closed);
        }
    }

    #[test]
    fn gate_opens_at_five_percent_holds_2900ms_and_closes_at_3000ms() {
        let mut gate = GfxOffGate::new();
        // Activity hits 5% -> opens immediately.
        let a = gate.step(GateInput {
            now_ms: 1_000,
            viewer_active: true,
            logging_active: false,
            is_gfx12: true,
            activity: ActivitySignals {
                gpu_busy_percent: Some(5),
                ..Default::default()
            },
        });
        assert_eq!(a, GateAction::Open);
        assert_eq!(gate.state(), GateState::Open);

        // Activity drops to 0% at t = 2000 -> stays open through t = 4900 (2.9 s).
        for t in [2_000, 3_000, 4_900] {
            let a = gate.step(GateInput {
                now_ms: t,
                viewer_active: true,
                logging_active: false,
                is_gfx12: true,
                activity: ActivitySignals {
                    gpu_busy_percent: Some(0),
                    ..Default::default()
                },
            });
            assert_eq!(a, GateAction::StayOpen, "at t={t}");
        }

        // At t = 5000 (3.0 s idle) -> closes.
        let a = gate.step(GateInput {
            now_ms: 5_000,
            viewer_active: true,
            logging_active: false,
            is_gfx12: true,
            activity: ActivitySignals {
                gpu_busy_percent: Some(0),
                ..Default::default()
            },
        });
        assert_eq!(a, GateAction::Close);
        assert_eq!(gate.state(), GateState::Closed);
    }

    #[test]
    fn gate_force_on_opens_while_idle_and_closes_immediately_on_auto() {
        let mut gate = GfxOffGate::new();
        gate.set_mode(ObserverMode::ForceOn);
        let a = gate.step(GateInput {
            now_ms: 100,
            viewer_active: true,
            logging_active: false,
            is_gfx12: true,
            activity: ActivitySignals::default(),
        });
        assert_eq!(a, GateAction::Open);

        gate.set_mode(ObserverMode::Auto);
        let a = gate.step(GateInput {
            now_ms: 200,
            viewer_active: true,
            logging_active: false,
            is_gfx12: true,
            activity: ActivitySignals::default(),
        });
        assert_eq!(a, GateAction::Close);
        assert_eq!(gate.state(), GateState::Closed);
    }

    #[test]
    fn gate_force_on_auto_reverts_after_15_minutes_without_viewer() {
        let mut gate = GfxOffGate::new();
        gate.set_mode(ObserverMode::ForceOn);
        // Viewer opens at t = 0.
        assert_eq!(
            gate.step(GateInput {
                now_ms: 0,
                viewer_active: true,
                logging_active: true,
                is_gfx12: true,
                activity: ActivitySignals::default(),
            }),
            GateAction::Open
        );
        // Viewer leaves at t = 1000 while recording keeps sampler active.
        assert_eq!(
            gate.step(GateInput {
                now_ms: 1_000,
                viewer_active: false,
                logging_active: true,
                is_gfx12: true,
                activity: ActivitySignals::default(),
            }),
            GateAction::StayOpen
        );
        // Just before 15 min: still ForceOn.
        assert_eq!(
            gate.step(GateInput {
                now_ms: 1_000 + FORCE_ON_AUTO_REVERT_MS - 1,
                viewer_active: false,
                logging_active: true,
                is_gfx12: true,
                activity: ActivitySignals::default(),
            }),
            GateAction::StayOpen
        );
        assert_eq!(gate.mode(), ObserverMode::ForceOn);
        // At 15 min with no viewer: reverts to Auto and closes immediately (GPU idle).
        assert_eq!(
            gate.step(GateInput {
                now_ms: 1_000 + FORCE_ON_AUTO_REVERT_MS,
                viewer_active: false,
                logging_active: true,
                is_gfx12: true,
                activity: ActivitySignals::default(),
            }),
            GateAction::Close
        );
        assert_eq!(gate.mode(), ObserverMode::Auto);
    }

    #[test]
    fn gate_closes_immediately_when_viewer_lease_expires_even_under_load() {
        let mut gate = GfxOffGate::new();
        assert_eq!(
            gate.step(GateInput {
                now_ms: 100,
                viewer_active: true,
                logging_active: false,
                is_gfx12: true,
                activity: ActivitySignals {
                    gpu_busy_percent: Some(90),
                    ..Default::default()
                },
            }),
            GateAction::Open
        );
        assert_eq!(
            gate.step(GateInput {
                now_ms: 4_000,
                viewer_active: false,
                logging_active: false,
                is_gfx12: true,
                activity: ActivitySignals {
                    gpu_busy_percent: Some(90),
                    ..Default::default()
                },
            }),
            GateAction::Close
        );
    }

    // -----------------------------------------------------------------------
    // 2. ObserverEngine behavioral tests (zero opens while idle, ring, KFD)
    // -----------------------------------------------------------------------

    #[test]
    fn engine_zero_device_opens_while_idle_and_observer_off_or_auto() {
        let dir = scratch_dir("zero-open");
        let clock = ScriptedClock::new(10_000);
        let (sysfs, _) = FakeSysfsBackend::gfx12();
        let (mmr, counts) = FakeMmrBackend::new();
        let logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let mut engine = ObserverEngine::new(Box::new(sysfs), Box::new(mmr), clock.clone(), logger);

        // 25 ticks with observer closed/inactive.
        for _ in 0..25 {
            assert!(engine.tick(false).is_none());
            clock.advance(100);
        }
        // 25 ticks with viewer open in Auto mode while GPU is idle (0% busy).
        for _ in 0..25 {
            engine.touch_viewer(None, clock.now_ms());
            let frame = engine.tick(false).expect("frame while viewer active");
            assert_eq!(frame.mmr_state, MmrState::IdleGated);
            assert!(frame.units.is_none());
            assert!(frame.se.is_none());
            clock.advance(100);
        }
        assert_eq!(counts.opens.load(Ordering::SeqCst), 0);
        assert_eq!(counts.reads.load(Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_opens_on_load_samples_50_times_and_closes_after_hold_off() {
        let dir = scratch_dir("load-cycle");
        let clock = ScriptedClock::new(100_000);
        let (sysfs, sysfs_state) = FakeSysfsBackend::gfx12();
        let (mmr, counts) = FakeMmrBackend::new();
        *counts.sample.lock().unwrap() = RawGfx12Sample {
            grbm_status: 1 << 31, // GUI_ACTIVE
            sdma0_status: Some(1),
            sdma1_status: Some(1),
            ..Default::default()
        };
        let logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let mut engine = ObserverEngine::new(Box::new(sysfs), Box::new(mmr), clock.clone(), logger);

        // Load rises to 5%: opens once, runs 50 MMR samples -> gui = 100.0%.
        sysfs_state.telemetry.lock().unwrap().gpu_busy_percent = Some(5);
        engine.touch_viewer(None, clock.now_ms());
        let frame = engine.tick(false).unwrap();
        assert_eq!(frame.mmr_state, MmrState::Active);
        assert_eq!(frame.mmr_samples, 50);
        assert_eq!(frame.units.unwrap().gui, 100.0);
        assert_eq!(counts.opens.load(Ordering::SeqCst), 1);
        assert_eq!(counts.reads.load(Ordering::SeqCst), 50);
        assert_eq!(counts.closes.load(Ordering::SeqCst), 0);

        // Load drops to 0%: stays open for 2.9 s, closes at 3.0 s.
        sysfs_state.telemetry.lock().unwrap().gpu_busy_percent = Some(0);
        clock.set(101_000);
        engine.touch_viewer(None, clock.now_ms());
        assert_eq!(engine.tick(false).unwrap().mmr_state, MmrState::Active);
        assert_eq!(counts.closes.load(Ordering::SeqCst), 0);

        clock.set(103_900);
        engine.touch_viewer(None, clock.now_ms());
        assert_eq!(engine.tick(false).unwrap().mmr_state, MmrState::Active);
        assert_eq!(counts.closes.load(Ordering::SeqCst), 0);

        clock.set(104_000);
        engine.touch_viewer(None, clock.now_ms());
        let idle_frame = engine.tick(false).unwrap();
        assert_eq!(idle_frame.mmr_state, MmrState::IdleGated);
        assert!(idle_frame.units.is_none());
        assert_eq!(counts.closes.load(Ordering::SeqCst), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_never_opens_non_gfx12_card_and_reports_unsupported() {
        let dir = scratch_dir("gc10");
        let clock = ScriptedClock::new(10_000);
        let (sysfs, sysfs_state) = FakeSysfsBackend::gfx12();
        sysfs_state.cards.lock().unwrap()[0].discovery = DiscoveryResult::Unsupported {
            gc_version: Some("10.3.6".to_string()),
            reason: "GFX12 (GC 12.x) only; this card is GC 10.3.6".to_string(),
        };
        sysfs_state.telemetry.lock().unwrap().gpu_busy_percent = Some(80);
        let (mmr, counts) = FakeMmrBackend::new();
        let logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let mut engine = ObserverEngine::new(Box::new(sysfs), Box::new(mmr), clock.clone(), logger);
        engine.set_mode(ObserverMode::ForceOn, None);
        engine.touch_viewer(None, clock.now_ms());
        let frame = engine.tick(false).unwrap();
        assert_eq!(frame.mmr_state, MmrState::Unsupported);
        assert!(frame.units.is_none());
        assert!(frame.mmr_note.unwrap().contains("10.3.6"));
        assert_eq!(counts.opens.load(Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_ring_buffer_caps_at_600_and_after_cursor_returns_deltas() {
        let dir = scratch_dir("ring");
        let clock = ScriptedClock::new(1_000);
        let (sysfs, _) = FakeSysfsBackend::gfx12();
        let (mmr, _) = FakeMmrBackend::new();
        let logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let mut engine = ObserverEngine::new(Box::new(sysfs), Box::new(mmr), clock.clone(), logger);
        for _ in 0..620 {
            engine.touch_viewer(None, clock.now_ms());
            engine.tick(false).unwrap();
            clock.advance(100);
        }
        assert_eq!(engine.ring.len(), RING_CAPACITY);
        assert_eq!(engine.ring.front().unwrap().seq, 21);
        assert_eq!(engine.ring.back().unwrap().seq, 620);

        let resp_latest = engine.build_live_response(None, true, clock.now_ms());
        assert_eq!(resp_latest.frames.len(), 1);
        assert_eq!(resp_latest.frames[0].seq, 620);

        let resp_delta = engine.build_live_response(Some(615), true, clock.now_ms());
        let seqs: Vec<u64> = resp_delta.frames.iter().map(|f| f.seq).collect();
        assert_eq!(seqs, vec![616, 617, 618, 619, 620]);

        // Huge gap caps at MAX_FRAMES_PER_POLL newest frames.
        let resp_capped = engine.build_live_response(Some(1), true, clock.now_ms());
        assert_eq!(resp_capped.frames.len(), MAX_FRAMES_PER_POLL);
        assert_eq!(resp_capped.frames.last().unwrap().seq, 620);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_sanitizes_remote_error_notes_and_logging_path() {
        let dir = scratch_dir("remote-sanitize");
        let clock = ScriptedClock::new(50_000);
        let (sysfs, _) = FakeSysfsBackend::gfx12();
        let (mmr, counts) = FakeMmrBackend::new();
        *counts.fail_open.lock().unwrap() = Some(MmrError {
            raw_os_error: Some(libc::EACCES),
            message: "permission denied opening /dev/dri/renderD128".to_string(),
            public_message: "permission denied opening GPU render node".to_string(),
        });
        let logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let mut engine = ObserverEngine::new(Box::new(sysfs), Box::new(mmr), clock.clone(), logger);
        engine.start_logging(None, clock.now_ms()).unwrap();
        engine.set_mode(ObserverMode::ForceOn, None);
        engine.touch_viewer(None, clock.now_ms());
        engine.tick(false).unwrap();

        let local = engine.build_live_response(None, true, clock.now_ms());
        assert!(local.logging.path.is_some());
        assert!(
            local.frames[0]
                .mmr_note
                .as_deref()
                .unwrap()
                .contains("/dev/dri/renderD128")
        );

        let remote = engine.build_live_response(None, false, clock.now_ms());
        assert!(remote.logging.path.is_none());
        assert!(remote.logging.filename.is_some());
        assert!(
            !remote.frames[0]
                .mmr_note
                .as_deref()
                .unwrap()
                .contains("/dev/dri")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // 3. Bounded CSV logger tests
    // -----------------------------------------------------------------------

    #[test]
    fn csv_columns_match_rows_and_missing_fields_are_empty_cells() {
        let dir = scratch_dir("csv-format");
        let mut logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let start_ms: Millis = 1_795_800_000_000;
        let status = logger.start("0000:03:00.0", start_ms).unwrap();
        assert!(status.active);
        let fname = status.filename.clone().unwrap();
        assert!(fname.starts_with("gpu-observer-0000-03-00.0-"));
        assert!(fname.ends_with(".csv"));

        // Frame 1: idle_gated with missing telemetry fields.
        let idle_frame = ObserverFrame {
            seq: 1,
            t: start_ms + 100,
            mmr_state: MmrState::IdleGated,
            mmr_note: Some("idle".to_string()),
            public_mmr_note: None,
            mmr_samples: 0,
            units: None,
            se: None,
            telemetry: BoardTelemetry {
                gpu_busy_percent: Some(2),
                reported_power_w: None,
                ..Default::default()
            },
            counter_csv: None,
        };
        logger.write_frame(&idle_frame);

        // Frame 2: active MMR + throttle names + full telemetry + optional counters.
        let active_frame = ObserverFrame {
            seq: 2,
            t: start_ms + 200,
            mmr_state: MmrState::Active,
            mmr_note: None,
            public_mmr_note: None,
            mmr_samples: 50,
            units: Some(UnitPercentages {
                gui: 84.0,
                cpc: 18.0,
                ..Default::default()
            }),
            se: Some(std::array::from_fn(|i| SePercentages {
                index: i as u8,
                spi: 78.0,
                ..Default::default()
            })),
            telemetry: BoardTelemetry {
                gpu_busy_percent: Some(82),
                reported_power_w: Some(245),
                pcie_speed_gts: Some(16.0),
                throttle_names: vec!["PPT0".to_string(), "TEMP_HOTSPOT".to_string()],
                throttle_raw: Some(0x10_0000_0001),
                ..Default::default()
            },
            counter_csv: Some(CounterCsvValues {
                ic_hit_est_pct: Some(82.5),
                ic_hit_lower_bound_pct: Some(41.2),
                pcie_shader_rd_gbps: Some(12.34),
                pcie_shader_wr_gbps: Some(3.45),
            }),
        };
        logger.write_frame(&active_frame);

        let stopped = logger.stop();
        assert!(!stopped.active);
        assert_eq!(stopped.rows, 2);

        let text = fs::read_to_string(dir.join(&fname)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        let header_cols: Vec<&str> = lines[0].split(',').collect();
        assert_eq!(header_cols.len(), CSV_COLUMNS.len());
        for line in &lines[1..] {
            assert_eq!(line.split(',').count(), CSV_COLUMNS.len());
        }

        // Verify idle_gated row has empty cells for MMR units, missing power, and absent counters.
        let row1: Vec<&str> = lines[1].split(',').collect();
        assert_eq!(row1[3], "idle_gated");
        assert_eq!(row1[5], ""); // gui_pct empty
        assert_eq!(row1[29], ""); // se0_cb_pct empty
        let power_idx = CSV_COLUMNS
            .iter()
            .position(|&c| c == "reported_power_w")
            .unwrap();
        assert_eq!(row1[power_idx], "");
        assert_eq!(row1[CSV_COLUMNS.len() - 4], "");
        assert_eq!(row1[CSV_COLUMNS.len() - 3], "");
        assert_eq!(row1[CSV_COLUMNS.len() - 2], "");
        assert_eq!(row1[CSV_COLUMNS.len() - 1], "");
        assert!(!lines[1].contains("65535"));

        // Verify active row values including trailing hardware-counter columns.
        let row2: Vec<&str> = lines[2].split(',').collect();
        assert_eq!(row2[3], "active");
        assert_eq!(row2[5], "84.0");
        assert_eq!(row2[power_idx], "245");
        let throttle_idx = CSV_COLUMNS
            .iter()
            .position(|&c| c == "throttle_names")
            .unwrap();
        assert_eq!(row2[throttle_idx], "PPT0;TEMP_HOTSPOT");
        assert_eq!(row2[throttle_idx + 1], "0x1000000001");
        assert_eq!(row2[CSV_COLUMNS.len() - 4], "82.5");
        assert_eq!(row2[CSV_COLUMNS.len() - 3], "41.2");
        assert_eq!(row2[CSV_COLUMNS.len() - 2], "12.34");
        assert_eq!(row2[CSV_COLUMNS.len() - 1], "3.45");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn csv_double_start_conflicts_and_stop_is_idempotent() {
        let dir = scratch_dir("csv-conflict");
        let mut logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        logger.start("0000:03:00.0", 1_000_000).unwrap();
        assert_eq!(
            logger.start("0000:03:00.0", 1_000_100),
            Err(LogError::AlreadyRecording)
        );
        let s1 = logger.stop();
        assert!(!s1.active);
        let s2 = logger.stop();
        assert!(!s2.active);
        assert_eq!(s1, s2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn csv_file_size_cap_stops_cleanly_without_partial_line() {
        let dir = scratch_dir("csv-file-cap");
        let header_len = format_csv_header().len() as u64;
        // Allow header plus exactly 1 row, not 2.
        let sample_frame = ObserverFrame {
            seq: 1,
            t: 1_000_100,
            mmr_state: MmrState::IdleGated,
            mmr_note: None,
            public_mmr_note: None,
            mmr_samples: 0,
            units: None,
            se: None,
            telemetry: BoardTelemetry::default(),
            counter_csv: None,
        };
        let clock = fixed_offset(0);
        let one_row_len = format_csv_row(&sample_frame, 1_000_000, &clock).len() as u64;
        let cap = header_len + one_row_len + 10;

        let mut logger =
            CsvLogger::with_caps_and_clock(dir.clone(), cap, 1024 * 1024, Box::new(clock));
        let st = logger.start("0000:03:00.0", 1_000_000).unwrap();
        let path = PathBuf::from(st.path.unwrap());
        logger.write_frame(&sample_frame);
        assert!(logger.is_active());
        logger.write_frame(&ObserverFrame {
            seq: 2,
            t: 1_000_200,
            ..sample_frame
        });
        assert!(!logger.is_active());
        let stopped = logger.status();
        assert_eq!(stopped.rows, 1);
        assert!(
            stopped
                .stopped_reason
                .as_deref()
                .unwrap()
                .contains("file size cap")
        );
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.ends_with('\n'));
        assert_eq!(contents.lines().count(), 2);
        assert!(contents.len() as u64 <= cap);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn csv_folder_cap_prunes_oldest_recordings() {
        let dir = scratch_dir("csv-folder-cap");
        let old1 = dir.join("gpu-observer-0000-03-00.0-20261127-010000.csv");
        let old2 = dir.join("gpu-observer-0000-03-00.0-20261127-020000.csv");
        fs::write(&old1, vec![b'a'; 2000]).unwrap();
        fs::write(&old2, vec![b'b'; 2000]).unwrap();

        let header_len = format_csv_header().len() as u64;
        // Folder cap fits old2 + new header, so old1 must be pruned.
        let folder_cap = 2000 + header_len + 200;
        let mut logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            folder_cap,
            folder_cap,
            Box::new(fixed_offset(0)),
        );
        logger.start("0000:03:00.0", 1_795_800_000_000).unwrap();
        assert!(!old1.exists(), "oldest recording should have been removed");
        assert!(old2.exists(), "newer recording should remain");
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // 4. Worker thread smoke test (wakes on get_live, shuts down cleanly)
    // -----------------------------------------------------------------------

    #[test]
    fn worker_thread_stays_dormant_until_viewer_and_shuts_down_cleanly() {
        let dir = scratch_dir("worker-thread");
        let (sysfs, _) = FakeSysfsBackend::gfx12();
        let (mmr, counts) = FakeMmrBackend::new();
        let clock = Arc::new(SystemObserverClock);
        let logger = CsvLogger::new(dir.clone());
        let observer =
            GpuObserver::spawn_with_backends(Box::new(sysfs), Box::new(mmr), clock, logger, 20)
                .unwrap();

        thread::sleep(Duration::from_millis(50));
        assert_eq!(counts.opens.load(Ordering::SeqCst), 0);

        let _ = observer.get_live(None, None, true);
        thread::sleep(Duration::from_millis(60));
        let resp = observer.get_live(None, None, true);
        assert!(!resp.frames.is_empty());
        assert_eq!(resp.frames[0].mmr_state, MmrState::IdleGated);
        assert_eq!(counts.opens.load(Ordering::SeqCst), 0);

        observer.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_does_not_open_while_a_newer_mode_request_is_unapplied() {
        let dir = scratch_dir("stale-mode");
        let clock = ScriptedClock::new(10_000);
        let (sysfs, _) = FakeSysfsBackend::gfx12();
        let (mmr, counts) = FakeMmrBackend::new();
        let logger = CsvLogger::new(dir.clone());
        let mut engine = ObserverEngine::new(Box::new(sysfs), Box::new(mmr), clock.clone(), logger);
        engine.set_mode(ObserverMode::ForceOn, None);
        engine.touch_viewer(None, clock.now_ms());

        // A route asked for something new while this tick was running.
        engine.mode_requests.fetch_add(1, Ordering::SeqCst);
        let frame = engine.tick(false).unwrap();
        assert_eq!(counts.opens.load(Ordering::SeqCst), 0);
        assert_eq!(frame.mmr_state, MmrState::IdleGated);

        // Once the worker has applied the request, the gate opens normally.
        engine.applied_mode_requests = engine.mode_requests.load(Ordering::SeqCst);
        clock.advance(100);
        engine.touch_viewer(None, clock.now_ms());
        let _ = engine.tick(false).unwrap();
        assert_eq!(counts.opens.load(Ordering::SeqCst), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    fn spawned_observer(name: &str) -> (GpuObserver, PathBuf) {
        let dir = scratch_dir(name);
        let (sysfs, _) = FakeSysfsBackend::gfx12();
        let (mmr, _) = FakeMmrBackend::new();
        let observer = GpuObserver::spawn_with_backends(
            Box::new(sysfs),
            Box::new(mmr),
            Arc::new(SystemObserverClock),
            CsvLogger::new(dir.clone()),
            20,
        )
        .unwrap();
        (observer, dir)
    }

    #[test]
    fn changing_card_ends_the_recording_with_a_reason() {
        let (observer, dir) = spawned_observer("slot-change-log");
        let started = observer.start_logging(None).unwrap();
        assert!(started.active);

        // A read asking for another card must not stop the recording (only POST /api/gpu/log may).
        let resp = observer.get_live(Some("0000:04:00.0"), None, false);
        assert!(resp.logging.active);
        let resp = observer.get_live(Some("0000:04:00.0"), None, true);
        assert!(resp.logging.active);

        // A local mode change naming another card does end it, with the reason.
        observer.set_mode(ObserverMode::Auto, Some("0000:04:00.0".to_string()));
        let resp = observer.get_live(None, None, true);
        assert!(!resp.logging.active);
        assert_eq!(
            resp.logging.stopped_reason.as_deref(),
            Some("GPU slot changed")
        );

        // The same card again is not a change and must not stop a new recording.
        let again = observer.start_logging(None).unwrap();
        assert!(again.active);
        let resp = observer.get_live(Some("0000:04:00.0"), None, true);
        assert!(resp.logging.active);
        observer.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_start_naming_another_card_is_refused_and_keeps_the_card() {
        let (observer, dir) = spawned_observer("start-while-recording");
        let first = observer.start_logging(None).unwrap();
        assert!(first.active);
        let card_before = observer.get_live(None, None, true).slot;

        let err = observer.start_logging(Some("0000:04:00.0".to_string()));
        assert!(matches!(err, Err(LogError::AlreadyRecording)));
        let resp = observer.get_live(None, None, true);
        assert!(resp.logging.active);
        assert_eq!(resp.slot, card_before);
        observer.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_recording_starts_after_shutdown() {
        let (observer, dir) = spawned_observer("start-after-shutdown");
        // Let the worker learn the card first, so only the shutdown check can refuse.
        let _ = observer.get_live(None, None, true);
        thread::sleep(Duration::from_millis(60));
        assert!(observer.get_live(None, None, true).slot.is_some());
        observer.shutdown();
        assert!(observer.start_logging(None).is_err());
        let csvs = fs::read_dir(&dir)
            .map(|it| {
                it.filter_map(Result::ok)
                    .filter(|e| e.path().extension().is_some_and(|x| x == "csv"))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(csvs, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_closes_fd_and_enters_backoff_on_ioctl_error() {
        let dir = scratch_dir("ioctl-err");
        let clock = ScriptedClock::new(10_000);
        let (sysfs, sysfs_state) = FakeSysfsBackend::gfx12();
        sysfs_state.telemetry.lock().unwrap().gpu_busy_percent = Some(50);
        let (mmr, counts) = FakeMmrBackend::new();
        *counts.fail_read.lock().unwrap() = Some(MmrError {
            raw_os_error: Some(libc::ENODEV),
            message: "GPU device unavailable (ENODEV)".to_string(),
            public_message: "GPU device unavailable (ENODEV)".to_string(),
        });
        let logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let mut engine = ObserverEngine::new(Box::new(sysfs), Box::new(mmr), clock.clone(), logger);

        engine.touch_viewer(None, clock.now_ms());
        let f1 = engine.tick(false).unwrap();
        assert_eq!(f1.mmr_state, MmrState::Error);
        assert_eq!(counts.opens.load(Ordering::SeqCst), 1);
        assert_eq!(counts.closes.load(Ordering::SeqCst), 1);

        // During backoff, does not re-open.
        clock.advance(500);
        engine.touch_viewer(None, clock.now_ms());
        let f2 = engine.tick(false).unwrap();
        assert_eq!(f2.mmr_state, MmrState::Error);
        assert_eq!(counts.opens.load(Ordering::SeqCst), 1);

        // After backoff expires and error clears, re-opens cleanly.
        *counts.fail_read.lock().unwrap() = None;
        clock.advance(ERROR_BACKOFF_MS);
        engine.touch_viewer(None, clock.now_ms());
        let f3 = engine.tick(false).unwrap();
        assert_eq!(f3.mmr_state, MmrState::Active);
        assert_eq!(counts.opens.load(Ordering::SeqCst), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_stops_recording_cleanly_when_card_disappears() {
        let dir = scratch_dir("card-gone");
        let clock = ScriptedClock::new(20_000);
        let (sysfs, sysfs_state) = FakeSysfsBackend::gfx12();
        let (mmr, _) = FakeMmrBackend::new();
        let logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let mut engine = ObserverEngine::new(Box::new(sysfs), Box::new(mmr), clock.clone(), logger);
        engine.start_logging(None, clock.now_ms()).unwrap();
        engine.tick(false).unwrap();
        assert!(engine.logging_status().active);

        sysfs_state.cards.lock().unwrap().clear();
        clock.advance(100);
        assert!(engine.tick(false).is_none());
        let st = engine.logging_status();
        assert!(!st.active);
        assert_eq!(st.stopped_reason.as_deref(), Some("GPU card disappeared"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_wakes_gate_on_kfd_or_fdinfo_activity() {
        let dir = scratch_dir("kfd-fdinfo");
        let clock = ScriptedClock::new(30_000);
        let (sysfs, sysfs_state) = FakeSysfsBackend::gfx12();
        let (mmr, counts) = FakeMmrBackend::new();
        let logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let mut engine = ObserverEngine::new(Box::new(sysfs), Box::new(mmr), clock.clone(), logger);

        // KFD active wakes gate even with 0% gpu_busy_percent.
        *sysfs_state.kfd_active.lock().unwrap() = true;
        engine.touch_viewer(None, clock.now_ms());
        assert_eq!(engine.tick(false).unwrap().mmr_state, MmrState::Active);
        assert_eq!(counts.opens.load(Ordering::SeqCst), 1);

        // Clear KFD, wait out KFD refresh + 3 s hold-off -> closes.
        *sysfs_state.kfd_active.lock().unwrap() = false;
        clock.advance(KFD_REFRESH_INTERVAL_MS);
        engine.touch_viewer(None, clock.now_ms());
        let _ = engine.tick(false);
        clock.advance(HOLD_OFF_MS);
        engine.touch_viewer(None, clock.now_ms());
        assert_eq!(engine.tick(false).unwrap().mmr_state, MmrState::IdleGated);
        assert_eq!(counts.closes.load(Ordering::SeqCst), 1);

        // DRM fdinfo activity wakes gate again.
        let mut active_slots = HashSet::new();
        active_slots.insert("0000:03:00.0".to_string());
        engine.update_fdinfo_activity(active_slots);
        clock.advance(100);
        engine.touch_viewer(None, clock.now_ms());
        assert_eq!(engine.tick(false).unwrap().mmr_state, MmrState::Active);
        assert_eq!(counts.opens.load(Ordering::SeqCst), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_sysfs_backend_reads_card1_fixture_tree() {
        let dir = scratch_dir("sysfs-card1");
        let dev = dir.join("drm/card1/device");
        let kfd = dir.join("kfd/proc");
        fs::create_dir_all(&kfd).unwrap();
        fs::create_dir_all(dev.join("ip_discovery/die/0/GC/0")).unwrap();
        fs::create_dir_all(dev.join("ip_discovery/die/0/SDMA0/0")).unwrap();
        fs::create_dir_all(dev.join("ip_discovery/die/0/SDMA1/0")).unwrap();
        fs::create_dir_all(dev.join("drm/renderD128")).unwrap();

        fs::write(
            dev.join("uevent"),
            "DRIVER=amdgpu\nPCI_ID=1002:7550\nPCI_SLOT_NAME=0000:03:00.0\n",
        )
        .unwrap();
        fs::write(dev.join("mem_info_vram_vendor"), "hynix\n").unwrap();
        fs::write(dev.join("gpu_busy_percent"), "12\n").unwrap();
        fs::write(dev.join("mem_busy_percent"), "6\n").unwrap();
        fs::write(dev.join("mem_info_vram_used"), "1048576\n").unwrap();
        fs::write(dev.join("mem_info_vram_total"), "17095983104\n").unwrap();
        fs::write(
            dev.join("gpu_metrics"),
            include_bytes!("../tests/fixtures/gpu/card1/gpu_metrics"),
        )
        .unwrap();
        fs::write(dev.join("ip_discovery/die/0/GC/0/major"), "12\n").unwrap();
        fs::write(dev.join("ip_discovery/die/0/GC/0/minor"), "0\n").unwrap();
        fs::write(dev.join("ip_discovery/die/0/GC/0/revision"), "1\n").unwrap();
        fs::write(
            dev.join("ip_discovery/die/0/GC/0/base_addr"),
            "0x00001260\n",
        )
        .unwrap();
        fs::write(
            dev.join("ip_discovery/die/0/SDMA0/0/base_addr"),
            "0x00001260\n",
        )
        .unwrap();
        fs::write(
            dev.join("ip_discovery/die/0/SDMA1/0/base_addr"),
            "0x00001260\n",
        )
        .unwrap();

        let backend = LinuxSysfsBackend::new(dir.join("drm"), kfd.clone());
        let cards = backend.discover_cards();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].slot, "0000:03:00.0");
        assert_eq!(cards[0].gc_version(), Some("12.0.1"));
        assert!(!cards[0].integrated);
        assert!(!backend.has_active_kfd_client());

        fs::create_dir_all(kfd.join("4242")).unwrap();
        assert!(backend.has_active_kfd_client());

        let (tel, mem_busy) = backend.read_telemetry(&cards[0]);
        assert_eq!(tel.gpu_busy_percent, Some(12));
        assert_eq!(mem_busy, Some(6));
        assert_eq!(tel.gfxclk_mhz, Some(21));
        assert_eq!(tel.uclk_mhz, Some(456));
        assert_eq!(tel.socclk_mhz, Some(619));
        assert_eq!(tel.reported_power_w, Some(22));
        assert_eq!(tel.temp_hotspot_c, Some(43));
        assert_eq!(tel.voltage_gfx_mv, Some(234));
        assert_eq!(tel.pcie_speed_gts, Some(2.5));
        assert_eq!(tel.vram_used_bytes, Some(1_048_576));
        let _ = fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // 5. Core API and DEV_INFO gating tests
    // -----------------------------------------------------------------------

    fn test_route_observer(
        dir: PathBuf,
        max_file_bytes: u64,
        max_folder_bytes: u64,
    ) -> (Arc<GpuObserver>, FakeMmrCounts, FakeSysfsState) {
        let (sysfs, sysfs_state) = FakeSysfsBackend::gfx12();
        let (mmr, mmr_counts) = FakeMmrBackend::new();
        let logger = CsvLogger::with_caps_and_clock(
            dir,
            max_file_bytes,
            max_folder_bytes,
            Box::new(fixed_offset(0)),
        );
        let observer = Arc::new(
            GpuObserver::spawn_with_backends(
                Box::new(sysfs),
                Box::new(mmr),
                Arc::new(SystemObserverClock),
                logger,
                20,
            )
            .unwrap(),
        );
        (observer, mmr_counts, sysfs_state)
    }

    #[test]
    fn dev_info_is_queried_only_while_open_and_cached_across_close() {
        let dir = scratch_dir("dev-info-gate");
        let clock = ScriptedClock::new(10_000);
        let (sysfs, sysfs_state) = FakeSysfsBackend::gfx12();
        let (mmr, counts) = FakeMmrBackend::new();
        let rx9070xt = ChipLayout {
            num_shader_engines: 4,
            num_shader_arrays_per_engine: 2,
            cu_active_number: 64,
            num_rb_pipes: 16,
            gl2c_cache_size: 8 * 1024 * 1024,
            mall_size: 64 * 1024 * 1024,
        };
        *counts.dev_info.lock().unwrap() = Some(rx9070xt);
        let logger = CsvLogger::with_caps_and_clock(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let mut engine = ObserverEngine::new(Box::new(sysfs), Box::new(mmr), clock.clone(), logger);

        // Idle in Auto mode: never opens and never queries DEV_INFO.
        engine.touch_viewer(None, clock.now_ms());
        let _ = engine.tick(false).unwrap();
        assert_eq!(counts.opens.load(Ordering::SeqCst), 0);
        assert_eq!(counts.dev_info_reads.load(Ordering::SeqCst), 0);
        assert_eq!(
            engine
                .build_live_response(None, true, clock.now_ms())
                .chip_layout,
            None
        );

        // Load opens the node -> DEV_INFO is queried once on the open descriptor.
        sysfs_state.telemetry.lock().unwrap().gpu_busy_percent = Some(20);
        clock.advance(100);
        engine.touch_viewer(None, clock.now_ms());
        let _ = engine.tick(false).unwrap();
        assert_eq!(counts.opens.load(Ordering::SeqCst), 1);
        assert_eq!(counts.dev_info_reads.load(Ordering::SeqCst), 1);
        assert_eq!(
            engine
                .build_live_response(None, true, clock.now_ms())
                .chip_layout,
            Some(rx9070xt)
        );

        // Gate closes after hold-off and later reopens: layout stays cached, no extra query.
        sysfs_state.telemetry.lock().unwrap().gpu_busy_percent = Some(0);
        clock.advance(100);
        engine.touch_viewer(None, clock.now_ms());
        let _ = engine.tick(false).unwrap();
        clock.advance(HOLD_OFF_MS);
        engine.touch_viewer(None, clock.now_ms());
        let _ = engine.tick(false).unwrap();
        assert_eq!(counts.closes.load(Ordering::SeqCst), 1);
        assert_eq!(
            engine
                .build_live_response(None, true, clock.now_ms())
                .chip_layout,
            Some(rx9070xt)
        );

        sysfs_state.telemetry.lock().unwrap().gpu_busy_percent = Some(25);
        clock.advance(100);
        engine.touch_viewer(None, clock.now_ms());
        let _ = engine.tick(false).unwrap();
        assert_eq!(counts.opens.load(Ordering::SeqCst), 2);
        assert_eq!(counts.dev_info_reads.load(Ordering::SeqCst), 1);

        // Switching slots clears the cached layout.
        engine.set_mode(ObserverMode::Auto, Some("0000:04:00.0".to_string()));
        assert_eq!(
            engine
                .build_live_response(None, true, clock.now_ms())
                .chip_layout,
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn public_api_controls_mode_logging_chip_layout_and_programs() {
        use std::os::unix::fs::symlink;

        let dir = scratch_dir("public-api");
        let proc_root = dir.join("proc");
        fs::create_dir_all(&proc_root).unwrap();

        let (sysfs, _) = FakeSysfsBackend::gfx12();
        let (mmr, counts) = FakeMmrBackend::new();
        let layout = ChipLayout {
            num_shader_engines: 4,
            num_shader_arrays_per_engine: 2,
            cu_active_number: 64,
            num_rb_pipes: 16,
            gl2c_cache_size: 8 * 1024 * 1024,
            mall_size: 64 * 1024 * 1024,
        };
        *counts.dev_info.lock().unwrap() = Some(layout);

        let clock = ScriptedClock::new(10_000);
        let logger = CsvLogger::with_caps_and_clock(
            dir.join("logs"),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
            Box::new(fixed_offset(0)),
        );
        let observer = GpuObserver::spawn_with_backends(
            Box::new(sysfs),
            Box::new(mmr),
            clock.clone(),
            logger,
            10,
        )
        .unwrap();

        assert_eq!(observer.mode(), ObserverMode::Auto);
        assert!(!observer.logging_status().active);
        assert_eq!(observer.chip_layout(), None);
        assert!(observer.list_programs_from(&proc_root).unwrap().is_empty());

        // Start a recording and switch to ForceOn so the worker opens the node once.
        let started = observer.start_logging(None).unwrap();
        assert!(started.active);
        assert!(observer.logging_status().active);

        let ctrl = observer.set_mode_state(ObserverMode::ForceOn, None);
        assert_eq!(ctrl.mode, ObserverMode::ForceOn);
        assert_eq!(observer.mode(), ObserverMode::ForceOn);

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while observer.chip_layout().is_none() && std::time::Instant::now() < deadline {
            let _ = observer.get_live(None, None, true);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(observer.chip_layout(), Some(layout));
        assert_eq!(
            observer.get_live(None, None, true).chip_layout,
            Some(layout)
        );

        // Switch to Off and stop recording so the worker goes dormant and does
        // not advance ScriptedClock via MMR inner sleeps during the fdinfo check.
        let _ = observer.set_mode(ObserverMode::Off, None);
        let stopped = observer.stop_logging();
        assert!(!stopped.active);
        assert!(!observer.logging_status().active);
        clock.advance(VIEWER_LEASE_MS + 100);
        thread::sleep(Duration::from_millis(30));

        // Two fdinfo samples compute engine share and feed active slots to the gate.
        let pid_dir = proc_root.join("777");
        fs::create_dir_all(pid_dir.join("fd")).unwrap();
        fs::create_dir_all(pid_dir.join("fdinfo")).unwrap();
        fs::write(pid_dir.join("comm"), "render-app\n").unwrap();
        symlink("/dev/dri/renderD128", pid_dir.join("fd/3")).unwrap();
        fs::write(
            pid_dir.join("fdinfo/3"),
            "drm-driver:\tamdgpu\ndrm-pdev:\t0000:03:00.0\ndrm-client-id:\t9\ndrm-resident-vram:\t8192 KiB\ndrm-engine-gfx:\t100000000 ns\n",
        )
        .unwrap();

        let p1 = observer.list_programs_from(&proc_root).unwrap();
        assert_eq!(p1.len(), 1);
        assert_eq!(p1[0].name, "render-app");
        assert_eq!(p1[0].gfx.state, fdinfo::RateState::Pending);

        clock.advance(1_000);
        fs::write(
            pid_dir.join("fdinfo/3"),
            "drm-driver:\tamdgpu\ndrm-pdev:\t0000:03:00.0\ndrm-client-id:\t9\ndrm-resident-vram:\t8192 KiB\ndrm-engine-gfx:\t300000000 ns\n",
        )
        .unwrap();
        let p2 = observer.list_programs_from(&proc_root).unwrap();
        assert_eq!(p2[0].gfx.state, fdinfo::RateState::Ok);
        assert!((p2[0].gfx.percent.unwrap() - 20.0).abs() < 1e-6);

        // Switching back to Auto with 0% sysfs busy still opens the gate because
        // list_programs_from fed the active slot signal (>= 5% gfx).
        let opens_before = counts.opens.load(Ordering::SeqCst);
        let _ = observer.set_mode(ObserverMode::Auto, None);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while counts.opens.load(Ordering::SeqCst) <= opens_before
            && std::time::Instant::now() < deadline
        {
            let _ = observer.get_live(None, None, true);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(counts.opens.load(Ordering::SeqCst) > opens_before);

        assert!(is_valid_slot("0000:03:00.0"));
        assert!(!is_valid_slot("../bad"));
        if let Some(d) = default_log_dir() {
            assert!(d.ends_with("gpu-observer/gpu-logs"));
        }

        observer.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_handlers_do_not_block_behind_100ms_mmr_sampling_window() {
        let dir = scratch_dir("no-mutex-starvation");
        let (observer, _, _) = test_route_observer(
            dir.clone(),
            DEFAULT_MAX_FILE_BYTES,
            DEFAULT_MAX_FOLDER_BYTES,
        );
        // Enable ForceOn and wake the worker so it enters the 50 x 2 ms MMR loop.
        observer.set_mode(ObserverMode::ForceOn, None);
        let _ = observer.get_live(None, None, true);
        // Wait until at least one active frame has been published so we know the
        // worker is actively cycling 100 ms MMR windows.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut saw_active = false;
        while std::time::Instant::now() < deadline {
            let resp = observer.get_live(None, None, true);
            if resp
                .frames
                .last()
                .is_some_and(|f| f.mmr_state == MmrState::Active)
            {
                saw_active = true;
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(saw_active, "worker did not publish an active MMR frame");

        // While the worker is mid-window, get_live and set_mode_state must return
        // well under one 100 ms frame (previously starved/blocked behind the lock).
        let t0 = std::time::Instant::now();
        for _ in 0..5 {
            let _ = observer.get_live(None, None, true);
            let _ = observer.set_mode_state(ObserverMode::ForceOn, None);
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(50),
            "observer HTTP calls blocked on worker loop: {elapsed:?}"
        );

        observer.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
