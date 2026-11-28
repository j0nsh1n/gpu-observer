//! In-process application state and command logic for the GPU Observer desktop app.
//!
//! Keeps command handlers decoupled from Tauri window handles so every gate,
//! lease, recording, and metadata rule can be verified with fake backends.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use observer_core::observer::LinuxSysfsBackend;
use observer_core::{
    BoardTelemetry, CardInfo, ChipLayout, GpuObserver, GpuProcess, LiveResponse, LoggingStatus,
    Millis, ObserverClock, ObserverControlState, ObserverMode, SysfsBackend, SystemObserverClock,
    default_log_dir,
};
use serde::{Deserialize, Serialize};

use crate::counters::{CountersClient, CountersPayload, resolve_socket_path};
use crate::counters_enable::{CountersEnableManager, CountersEnableStatus};
use crate::shell::is_window_viewing;

/// Minimum interval between `/proc/<pid>/fdinfo` program scans during 10 Hz live polling.
pub const PROGRAMS_REFRESH_MS: u64 = 2_000;

/// Read-only card metadata collected from sysfs (never opens render nodes).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardMetadata {
    pub card: Option<String>,
    pub slot: Option<String>,
    pub model: Option<String>,
    pub pci_id: Option<String>,
    pub gc_version: Option<String>,
    pub mmr_supported: bool,
    pub vram_total_bytes: Option<u64>,
}

/// Seam for read-only sysfs card metadata lookup in `app_info`.
pub trait CardProbe: Send + Sync {
    fn probe(&self) -> CardMetadata;
}

/// Production sysfs probe reading `/sys/class/drm` without opening any DRM device.
pub struct SysfsCardProbe {
    drm_root: PathBuf,
    kfd_proc_root: PathBuf,
}

impl SysfsCardProbe {
    pub fn system() -> Self {
        Self::new(
            PathBuf::from("/sys/class/drm"),
            PathBuf::from("/sys/class/kfd/kfd/proc"),
        )
    }

    pub fn new(drm_root: PathBuf, kfd_proc_root: PathBuf) -> Self {
        SysfsCardProbe {
            drm_root,
            kfd_proc_root,
        }
    }
}

fn pick_default_card(cards: &[CardInfo]) -> Option<&CardInfo> {
    cards
        .iter()
        .find(|c| !c.integrated && c.gfx12_target().is_some())
        .or_else(|| cards.iter().find(|c| !c.integrated))
        .or_else(|| cards.first())
}

fn parse_uevent_pci_id(device_dir: &std::path::Path) -> Option<String> {
    let text = fs::read_to_string(device_dir.join("uevent")).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix("PCI_ID="))
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
}

fn read_vram_total(device_dir: &std::path::Path) -> Option<u64> {
    fs::read_to_string(device_dir.join("mem_info_vram_total"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

impl CardProbe for SysfsCardProbe {
    fn probe(&self) -> CardMetadata {
        let backend = LinuxSysfsBackend::new(self.drm_root.clone(), self.kfd_proc_root.clone());
        let cards = backend.discover_cards();
        let Some(card) = pick_default_card(&cards) else {
            return CardMetadata::default();
        };
        CardMetadata {
            card: Some(card.card.clone()),
            slot: Some(card.slot.clone()),
            model: Some(card.model.clone()),
            pci_id: parse_uevent_pci_id(&card.device_dir),
            gc_version: card.gc_version().map(str::to_string),
            mmr_supported: card.gfx12_target().is_some(),
            vram_total_bytes: read_vram_total(&card.device_dir),
        }
    }
}

/// Reply for the `app_info` command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppInfo {
    pub version: String,
    pub card: Option<String>,
    pub slot: Option<String>,
    pub model: Option<String>,
    pub pci_id: Option<String>,
    pub gc_version: Option<String>,
    pub mmr_supported: bool,
    pub chip_layout: Option<ChipLayout>,
    pub vram_total_bytes: Option<u64>,
    pub log_dir: Option<String>,
}

/// Action accepted by `observer_log`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogAction {
    Start,
    Stop,
}

/// Reply for `observer_live`: paused without a lease when the window is hidden
/// or minimised, otherwise the live observer payload plus ranked GPU programs.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ObserverLiveReply {
    Paused {
        paused: bool,
        mode: ObserverMode,
        logging: LoggingStatus,
        /// Same clock as `logging.started_at`, so a recording's elapsed time keeps counting.
        server_time: Millis,
    },
    Live {
        paused: bool,
        #[serde(flatten)]
        live: Box<LiveResponse>,
        programs: Vec<GpuProcess>,
        programs_error: Option<String>,
        counters: Option<Box<CountersPayload>>,
        counters_status: CountersEnableStatus,
    },
}

impl ObserverLiveReply {
    #[cfg(test)]
    pub fn is_paused(&self) -> bool {
        matches!(self, ObserverLiveReply::Paused { .. })
    }

    pub fn is_recording(&self) -> bool {
        match self {
            ObserverLiveReply::Paused { logging, .. } => logging.active,
            ObserverLiveReply::Live { live, .. } => live.logging.active,
        }
    }
}

#[derive(Default)]
struct ProgramsCache {
    last_scan_ms: Option<Millis>,
    /// Last scan that succeeded; the "a program uses the card" signal is only trusted while this is recent.
    last_ok_scan_ms: Option<Millis>,
    programs: Vec<GpuProcess>,
    error: Option<String>,
}

/// Shared state held by the Tauri process.
pub struct AppState {
    observer: Arc<GpuObserver>,
    counters: Arc<CountersClient>,
    counters_enable: Arc<CountersEnableManager>,
    probe: Arc<dyn CardProbe>,
    proc_root: PathBuf,
    log_dir: Option<PathBuf>,
    clock: Arc<dyn ObserverClock>,
    programs_cache: Arc<Mutex<ProgramsCache>>,
    last_telemetry: Mutex<Option<BoardTelemetry>>,
    last_slot: Mutex<Option<String>>,
    title_recording: AtomicBool,
}

/// After this long without a successful scan the fdinfo activity signal is dropped, so it can only
/// delay a close, never hold the render node open on its own (sysfs busy and KFD still open the gate).
pub const FDINFO_STALE_MS: u64 = 2 * PROGRAMS_REFRESH_MS;

/// Clears the observer's fdinfo activity set when no scan has succeeded recently.
fn clear_fdinfo_if_stale(
    observer: &GpuObserver,
    cache: &Mutex<ProgramsCache>,
    now_ms: Millis,
) -> bool {
    let stale = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last_ok_scan_ms
        .is_none_or(|t| now_ms.saturating_sub(t) >= FDINFO_STALE_MS);
    if stale {
        observer.update_fdinfo_activity(HashSet::new());
    }
    stale
}

impl AppState {
    /// Creates the production state with the real dormant `GpuObserver` and
    /// optional non-root `gpu-counters` Unix socket client.
    pub fn new_system() -> io::Result<Self> {
        let log_dir = default_log_dir()
            .ok_or_else(|| io::Error::other("could not resolve XDG_STATE_HOME or HOME"))?;
        let observer = Arc::new(GpuObserver::spawn(log_dir.clone())?);
        let clock: Arc<dyn ObserverClock> = Arc::new(SystemObserverClock);
        let socket_path = resolve_socket_path();
        let counters = Arc::new(CountersClient::spawn(socket_path.clone(), clock.clone())?);
        let counters_enable = Arc::new(CountersEnableManager::new_system(
            socket_path,
            Arc::clone(&counters),
            Some(log_dir.as_path()),
        ));
        let state = Self::with_components_and_counters_enable(
            observer,
            counters,
            counters_enable,
            Arc::new(SysfsCardProbe::system()),
            PathBuf::from("/proc"),
            Some(log_dir),
            clock,
        );
        state.spawn_fdinfo_expiry()?;
        Ok(state)
    }

    /// Creates state with injected backends and a detached counter client for deterministic testing.
    #[cfg(test)]
    pub fn with_components(
        observer: Arc<GpuObserver>,
        probe: Arc<dyn CardProbe>,
        proc_root: PathBuf,
        log_dir: Option<PathBuf>,
        clock: Arc<dyn ObserverClock>,
    ) -> Self {
        let counters = Arc::new(CountersClient::detached(clock.clone()));
        Self::with_components_and_counters(observer, counters, probe, proc_root, log_dir, clock)
    }

    /// Creates state with injected observer and counter client backends.
    #[cfg(test)]
    pub fn with_components_and_counters(
        observer: Arc<GpuObserver>,
        counters: Arc<CountersClient>,
        probe: Arc<dyn CardProbe>,
        proc_root: PathBuf,
        log_dir: Option<PathBuf>,
        clock: Arc<dyn ObserverClock>,
    ) -> Self {
        let counters_enable = Arc::new(CountersEnableManager::new_system(
            PathBuf::from("/nonexistent/gpu-counters-test.sock"),
            Arc::clone(&counters),
            log_dir.as_deref(),
        ));
        Self::with_components_and_counters_enable(
            observer,
            counters,
            counters_enable,
            probe,
            proc_root,
            log_dir,
            clock,
        )
    }

    /// Creates state with injected observer, counter client, and enable launcher backends.
    pub fn with_components_and_counters_enable(
        observer: Arc<GpuObserver>,
        counters: Arc<CountersClient>,
        counters_enable: Arc<CountersEnableManager>,
        probe: Arc<dyn CardProbe>,
        proc_root: PathBuf,
        log_dir: Option<PathBuf>,
        clock: Arc<dyn ObserverClock>,
    ) -> Self {
        let csv_counters = Arc::clone(&counters);
        observer.set_counter_csv_provider(Arc::new(move |slot, telemetry, now_ms| {
            csv_counters.csv_values(slot, telemetry, now_ms)
        }));
        AppState {
            observer,
            counters,
            counters_enable,
            probe,
            proc_root,
            log_dir,
            clock,
            programs_cache: Arc::new(Mutex::new(ProgramsCache::default())),
            last_telemetry: Mutex::new(None),
            last_slot: Mutex::new(None),
            title_recording: AtomicBool::new(false),
        }
    }

    /// Handles `observer_live(after)`.
    ///
    /// When the window is hidden or minimised, returns `{ paused: true }`
    /// without refreshing the viewer lease or scanning `/proc`.
    pub fn observer_live(
        &self,
        after: Option<u64>,
        visible: bool,
        minimized: bool,
    ) -> ObserverLiveReply {
        if !is_window_viewing(visible, minimized) {
            // A paused window stops the scans, so its old activity signal must not keep the node open.
            self.observer.update_fdinfo_activity(HashSet::new());
            return ObserverLiveReply::Paused {
                paused: true,
                mode: self.observer.mode(),
                logging: self.observer.logging_status(),
                server_time: self.clock.now_ms(),
            };
        }
        // Scan first: get_live wakes the worker, which must not act on an old activity signal.
        let (programs, programs_error) = self.cached_programs();
        let live = self.observer.get_live(None, after, true);
        if let Some(ref slot) = live.slot {
            *self.last_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(slot.clone());
        }
        let latest_tel = {
            let mut cached = self
                .last_telemetry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(frame) = live.frames.last() {
                *cached = Some(frame.telemetry.clone());
            }
            cached.clone()
        };
        let counters = self
            .counters
            .snapshot(live.slot.as_deref(), latest_tel.as_ref())
            .map(Box::new);
        let counters_status = self.counters_enable.status();
        ObserverLiveReply::Live {
            paused: false,
            live: Box::new(live),
            programs,
            programs_error,
            counters,
            counters_status,
        }
    }

    /// Handles `counters_enable()` using the observer's own detected card slot (never page input).
    pub fn counters_enable(&self) -> CountersEnableStatus {
        let slot = self
            .last_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .or_else(|| self.probe.probe().slot);
        self.counters_enable.enable(slot.as_deref())
    }

    /// Handles `observer_mode(mode)`.
    pub fn observer_mode(&self, mode: ObserverMode) -> ObserverControlState {
        self.observer.set_mode_state(mode, None)
    }

    /// Handles `observer_log(action)`.
    pub fn observer_log(&self, action: LogAction) -> Result<LoggingStatus, String> {
        match action {
            LogAction::Start => self
                .observer
                .start_logging(None)
                .map_err(|err| err.to_string()),
            LogAction::Stop => Ok(self.observer.stop_logging()),
        }
    }

    /// Handles `app_info()`. Does not refresh the viewer lease or open any render node.
    pub fn app_info(&self) -> AppInfo {
        let meta = self.probe.probe();
        AppInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
            card: meta.card,
            slot: meta.slot,
            model: meta.model,
            pci_id: meta.pci_id,
            gc_version: meta.gc_version,
            mmr_supported: meta.mmr_supported,
            chip_layout: self.observer.chip_layout(),
            vram_total_bytes: meta.vram_total_bytes,
            log_dir: self.log_dir.as_ref().map(|p| p.display().to_string()),
        }
    }

    /// Returns `true` when the recorded title state changed and the window
    /// title should be updated.
    pub fn take_title_change(&self, recording: bool) -> bool {
        self.title_recording.swap(recording, Ordering::Relaxed) != recording
    }

    /// Stops the background observer and counter threads, closes any open render
    /// node, and flushes and closes any active CSV recording with reason `"shutdown"`.
    pub fn shutdown(&self) {
        self.counters.shutdown();
        self.observer.shutdown();
    }

    /// Starts a background check that drops a stale fdinfo activity signal when the page stops
    /// polling (for example a hidden window during a recording), which no command call would catch.
    fn spawn_fdinfo_expiry(&self) -> io::Result<()> {
        let observer = Arc::clone(&self.observer);
        let cache = Arc::clone(&self.programs_cache);
        let clock = Arc::clone(&self.clock);
        std::thread::Builder::new()
            .name("fdinfo-expiry".to_string())
            .spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(PROGRAMS_REFRESH_MS / 2));
                    clear_fdinfo_if_stale(&observer, &cache, clock.now_ms());
                }
            })?;
        Ok(())
    }

    /// Clears the fdinfo activity signal when no scan has succeeded within `FDINFO_STALE_MS`.
    #[cfg(test)]
    pub fn expire_stale_fdinfo(&self) -> bool {
        clear_fdinfo_if_stale(&self.observer, &self.programs_cache, self.clock.now_ms())
    }

    fn cached_programs(&self) -> (Vec<GpuProcess>, Option<String>) {
        let now_ms = self.clock.now_ms();
        let needs_scan = {
            let cache = self
                .programs_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache
                .last_scan_ms
                .is_none_or(|prev| now_ms.saturating_sub(prev) >= PROGRAMS_REFRESH_MS)
        };
        if needs_scan {
            let scan = self.observer.list_programs_from(&self.proc_root);
            let mut cache = self
                .programs_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // A failed scan still waits the refresh interval (no 10 Hz rescans), but drops the activity signal.
            cache.last_scan_ms = Some(now_ms);
            match scan {
                Ok(list) => {
                    cache.programs = list;
                    cache.error = None;
                    cache.last_ok_scan_ms = Some(now_ms);
                }
                Err(err) => {
                    cache.error = Some(err);
                    cache.last_ok_scan_ms = None;
                    self.observer.update_fdinfo_activity(HashSet::new());
                }
            }
            (cache.programs.clone(), cache.error.clone())
        } else {
            let cache = self
                .programs_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (cache.programs.clone(), cache.error.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use observer_core::clock::fixed_offset;
    use observer_core::{
        BoardTelemetry, CsvLogger, DiscoveryResult, Gfx12Target, MmrBackend, MmrError, MmrState,
        RawGfx12Sample,
    };
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::thread;
    use std::time::Duration;

    const TEST_SLOT: &str = "0000:03:00.0";

    fn scratch_dir(label: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("home-server-dashboard-scratch")
            .join("gpu-observer")
            .join("app")
            .join("s2")
            .join(format!("test-{label}-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    struct TestClock {
        now_ms: AtomicU64,
    }

    impl TestClock {
        fn new(start: Millis) -> Arc<Self> {
            Arc::new(TestClock {
                now_ms: AtomicU64::new(start),
            })
        }

        fn advance(&self, delta: u64) {
            self.now_ms.fetch_add(delta, Ordering::SeqCst);
        }
    }

    impl ObserverClock for TestClock {
        fn now_ms(&self) -> Millis {
            self.now_ms.load(Ordering::SeqCst)
        }

        fn sleep_ms(&self, _ms: u64) {}
    }

    struct FakeSysfs {
        busy_pct: Arc<AtomicU64>,
    }

    impl FakeSysfs {
        fn new(busy_pct: u32) -> (Self, Arc<AtomicU64>) {
            let busy = Arc::new(AtomicU64::new(u64::from(busy_pct)));
            (
                FakeSysfs {
                    busy_pct: Arc::clone(&busy),
                },
                busy,
            )
        }
    }

    impl SysfsBackend for FakeSysfs {
        fn discover_cards(&self) -> Vec<CardInfo> {
            vec![CardInfo {
                slot: TEST_SLOT.to_string(),
                card: "card1".to_string(),
                model: "Radeon RX 9070 XT".to_string(),
                integrated: false,
                device_dir: PathBuf::from("/nonexistent"),
                discovery: DiscoveryResult::Supported(Gfx12Target {
                    gc_version: "12.0.1".to_string(),
                    gc_base: 0,
                    sdma0_base: Some(0),
                    sdma1_base: Some(0),
                    render_node: "renderD128".to_string(),
                }),
            }]
        }

        fn read_telemetry(&self, _card: &CardInfo) -> (BoardTelemetry, Option<u32>) {
            let busy = self.busy_pct.load(Ordering::SeqCst) as u32;
            (
                BoardTelemetry {
                    gpu_busy_percent: Some(busy),
                    umc_busy_percent: Some(busy / 2),
                    gfxclk_mhz: Some(2850),
                    uclk_mhz: Some(1258),
                    reported_power_w: Some(290),
                    temp_hotspot_c: Some(82),
                    temp_edge_c: Some(61),
                    vram_used_bytes: Some(4 * 1024 * 1024 * 1024),
                    vram_total_bytes: Some(16 * 1024 * 1024 * 1024),
                    ..Default::default()
                },
                Some(busy / 2),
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
        layout: ChipLayout,
    }

    impl FakeMmr {
        fn new() -> (Self, FakeMmrCounters) {
            let counters = FakeMmrCounters::default();
            let layout = ChipLayout {
                num_shader_engines: 4,
                num_shader_arrays_per_engine: 2,
                cu_active_number: 64,
                num_rb_pipes: 16,
                gl2c_cache_size: 8 * 1024 * 1024,
                mall_size: 64 * 1024 * 1024,
            };
            (
                FakeMmr {
                    counters: counters.clone(),
                    layout,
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
            Ok(self.layout)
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

    struct StaticProbe;

    impl CardProbe for StaticProbe {
        fn probe(&self) -> CardMetadata {
            CardMetadata {
                card: Some("card1".to_string()),
                slot: Some(TEST_SLOT.to_string()),
                model: Some("Radeon RX 9070 XT".to_string()),
                pci_id: Some("1002:7550".to_string()),
                gc_version: Some("12.0.1".to_string()),
                mmr_supported: true,
                vram_total_bytes: Some(16 * 1024 * 1024 * 1024),
            }
        }
    }

    fn build_test_state(
        label: &str,
        busy_pct: u32,
    ) -> (AppState, FakeMmrCounters, Arc<TestClock>, PathBuf) {
        let root = scratch_dir(label);
        let log_dir = root.join("logs");
        let proc_dir = root.join("proc");
        fs::create_dir_all(&proc_dir).unwrap();
        let clock = TestClock::new(1_700_000_000_000);
        let (sysfs, _busy) = FakeSysfs::new(busy_pct);
        let (mmr, counters) = FakeMmr::new();
        let logger = CsvLogger::with_caps_and_clock(
            log_dir.clone(),
            10 * 1024 * 1024,
            50 * 1024 * 1024,
            Box::new(fixed_offset(0)),
        );
        let observer = Arc::new(
            GpuObserver::spawn_with_backends(
                Box::new(sysfs),
                Box::new(mmr),
                clock.clone(),
                logger,
                10,
            )
            .unwrap(),
        );
        let state = AppState::with_components(
            observer,
            Arc::new(StaticProbe),
            proc_dir,
            Some(log_dir),
            clock.clone(),
        );
        (state, counters, clock, root)
    }

    fn wait_for_frames(state: &AppState, min_frames: usize) -> ObserverLiveReply {
        let mut last = state.observer_live(None, true, false);
        for _ in 0..80 {
            if let ObserverLiveReply::Live { ref live, .. } = last
                && live.frames.len() >= min_frames
            {
                return last;
            }
            thread::sleep(Duration::from_millis(15));
            last = state.observer_live(None, true, false);
        }
        last
    }

    #[test]
    fn hidden_or_minimized_window_gives_no_lease_and_never_opens_node() {
        let (state, counters, _clock, root) = build_test_state("hidden", 80);
        state.observer_mode(ObserverMode::ForceOn);

        let hidden = state.observer_live(None, false, false);
        assert!(hidden.is_paused());
        let minimized = state.observer_live(None, true, true);
        assert!(minimized.is_paused());

        let json = serde_json::to_value(&hidden).unwrap();
        assert_eq!(json["paused"], serde_json::Value::Bool(true));

        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            counters.opens.load(Ordering::SeqCst),
            0,
            "hidden/minimized calls must never refresh the lease or open MMR"
        );
        assert!(!counters.is_open.load(Ordering::SeqCst));

        state.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn off_mode_never_opens_render_node() {
        let (state, counters, _clock, root) = build_test_state("off", 95);
        let ctrl = state.observer_mode(ObserverMode::Off);
        assert_eq!(ctrl.mode, ObserverMode::Off);

        let reply = wait_for_frames(&state, 1);
        match reply {
            ObserverLiveReply::Live { live, .. } => {
                assert_eq!(live.mode, ObserverMode::Off);
                assert!(!live.frames.is_empty());
                assert_eq!(live.frames[0].mmr_state, MmrState::IdleGated);
            }
            ObserverLiveReply::Paused { .. } => panic!("expected live reply"),
        }
        assert_eq!(
            counters.opens.load(Ordering::SeqCst),
            0,
            "Off mode must never open the render node"
        );

        state.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn closing_stops_and_flushes_active_recording() {
        let (state, counters, _clock, root) = build_test_state("close-rec", 85);
        let status = state.observer_log(LogAction::Start).unwrap();
        assert!(status.active);
        let path = PathBuf::from(status.path.expect("recording path"));

        // Wait until at least one frame has been written to the CSV.
        for _ in 0..80 {
            if state.observer.logging_status().rows >= 1 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            state.observer.logging_status().rows >= 1,
            "expected at least one CSV row before shutdown"
        );

        state.shutdown();
        let final_status = state.observer.logging_status();
        assert!(!final_status.active);
        assert_eq!(final_status.stopped_reason.as_deref(), Some("shutdown"));
        assert!(!counters.is_open.load(Ordering::SeqCst));

        let csv_text = fs::read_to_string(&path).unwrap();
        assert!(csv_text.ends_with('\n'));
        assert!(csv_text.lines().count() >= 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn app_info_reports_metadata_and_chip_layout_without_opening_node() {
        let (state, counters, _clock, root) = build_test_state("app-info", 90);
        let before = state.app_info();
        assert_eq!(before.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(before.card.as_deref(), Some("card1"));
        assert_eq!(before.pci_id.as_deref(), Some("1002:7550"));
        assert!(before.mmr_supported);
        assert!(before.chip_layout.is_none());
        assert_eq!(counters.opens.load(Ordering::SeqCst), 0);

        // Once a visible viewer wakes the busy card, chip_layout populates via AMDGPU_INFO_DEV_INFO.
        let _ = wait_for_frames(&state, 1);
        let after = state.app_info();
        let layout = after.chip_layout.expect("chip layout after MMR open");
        assert_eq!(layout.num_shader_engines, 4);
        assert_eq!(layout.num_shader_arrays_per_engine, 2);
        assert_eq!(layout.cu_active_number, 64);
        assert_eq!(layout.num_rb_pipes, 16);

        state.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_fdinfo_signal_is_dropped_after_scans_stop() {
        let (state, _counters, clock, _root) = build_test_state("fdinfo-stale", 0);
        // No successful scan yet: the signal counts as stale and is cleared.
        assert!(state.expire_stale_fdinfo());
        // A successful scan makes it fresh.
        let _ = state.observer_live(None, true, false);
        assert!(!state.expire_stale_fdinfo());
        // Scans stop (hidden page): after FDINFO_STALE_MS it is dropped.
        clock.advance(FDINFO_STALE_MS + 1);
        assert!(state.expire_stale_fdinfo());
    }

    #[test]
    fn observer_live_includes_programs_list_from_proc_fdinfo() {
        let (state, _counters, clock, root) = build_test_state("progs", 0);
        let proc_root = root.join("proc");
        let pdir = proc_root.join("4242");
        fs::create_dir_all(pdir.join("fd")).unwrap();
        fs::create_dir_all(pdir.join("fdinfo")).unwrap();
        fs::write(pdir.join("comm"), "game.exe\n").unwrap();
        symlink("/dev/dri/renderD128", pdir.join("fd").join("7")).unwrap();
        fs::write(
            pdir.join("fdinfo").join("7"),
            format!(
                "drm-driver:\tamdgpu\ndrm-pdev:\t{TEST_SLOT}\ndrm-client-id:\t9\ndrm-resident-vram:\t524288 KiB\ndrm-engine-gfx:\t100000000 ns\n"
            ),
        )
        .unwrap();

        // First visible call discovers the active card; wait for worker to publish card slot.
        let _ = wait_for_frames(&state, 1);
        clock.advance(PROGRAMS_REFRESH_MS + 100);
        let r1 = state.observer_live(None, true, false);
        match r1 {
            ObserverLiveReply::Live { programs, .. } => {
                assert_eq!(programs.len(), 1);
                assert_eq!(programs[0].name, "game.exe");
                assert_eq!(programs[0].pid, 4242);
            }
            ObserverLiveReply::Paused { .. } => panic!("expected live reply"),
        }

        // Advance engine counter and clock to verify rate calculation on next refresh.
        fs::write(
            pdir.join("fdinfo").join("7"),
            format!(
                "drm-driver:\tamdgpu\ndrm-pdev:\t{TEST_SLOT}\ndrm-client-id:\t9\ndrm-resident-vram:\t524288 KiB\ndrm-engine-gfx:\t1100000000 ns\n"
            ),
        )
        .unwrap();
        clock.advance(PROGRAMS_REFRESH_MS);
        let r2 = state.observer_live(None, true, false);
        match r2 {
            ObserverLiveReply::Live { programs, .. } => {
                assert_eq!(programs.len(), 1);
                let pct = programs[0].gfx.percent.expect("gfx rate after 2nd scan");
                assert!((pct - 50.0).abs() < 1.0, "expected ~50%, got {pct}");
            }
            ObserverLiveReply::Paused { .. } => panic!("expected live reply"),
        }

        state.shutdown();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn observer_live_and_csv_expose_counters_when_present_and_empty_when_absent() {
        use crate::counters::{IcEstimateStatus, parse_protocol_line};
        use observer_core::CSV_COLUMNS;

        let (state, _counters, clock, root) = build_test_state("counters-e2e", 40);
        // Without any counter service, counters is None.
        let r0 = wait_for_frames(&state, 1);
        let last_seq = match r0 {
            ObserverLiveReply::Live { live, counters, .. } => {
                assert!(counters.is_none());
                live.frames.last().unwrap().seq
            }
            ObserverLiveReply::Paused { .. } => panic!("expected live reply"),
        };

        // Inject alternating L2 and PCIe samples (multiplexed) into the detached client.
        let t0 = clock.now_ms();
        let l2 = parse_protocol_line(
            r#"{"v":1,"t_ms":1000,"window_ms":500,"slot":"0000:03:00.0","state":"counting","l2_fabric_rd_bytes":500000000000,"l2_fabric_wr_bytes":100000000000,"pcie_shader_rd_bytes":null,"pcie_shader_wr_bytes":null,"multiplexed":true,"note":null}"#,
        )
        .unwrap();
        let pcie = parse_protocol_line(
            r#"{"v":1,"t_ms":1500,"window_ms":500,"slot":"0000:03:00.0","state":"counting","l2_fabric_rd_bytes":null,"l2_fabric_wr_bytes":null,"pcie_shader_rd_bytes":7500000000,"pcie_shader_wr_bytes":2500000000,"multiplexed":true,"note":null}"#,
        )
        .unwrap();
        state.counters.inject_sample(l2, t0);
        state.counters.inject_sample(pcie, t0 + 500);
        clock.advance(600);

        // Even an incremental poll (`after: Some(last_seq)`) keeps the cached telemetry for IC estimate.
        let r1 = state.observer_live(Some(last_seq), true, false);
        match r1 {
            ObserverLiveReply::Live { counters, .. } => {
                let c = counters.expect("counters present");
                assert!((c.l2_fabric_rd_gbps.unwrap() - 1000.0).abs() < 1e-6);
                assert!((c.l2_fabric_wr_gbps.unwrap() - 200.0).abs() < 1e-6);
                assert!((c.pcie_shader_rd_gbps.unwrap() - 15.0).abs() < 1e-6);
                assert!((c.pcie_shader_wr_gbps.unwrap() - 5.0).abs() < 1e-6);
                let ic = c.ic_estimate.expect("IC estimate present");
                assert_eq!(ic.status, IcEstimateStatus::Estimate);
                assert!(ic.hit_est_pct.unwrap() > 80.0);
                assert!(ic.lower_bound_pct.unwrap() > 40.0);
            }
            ObserverLiveReply::Paused { .. } => panic!("expected live reply"),
        }

        // Start CSV recording and verify trailing counter columns are written.
        let status = state.observer_log(LogAction::Start).unwrap();
        let path = PathBuf::from(status.path.expect("recording path"));
        for _ in 0..80 {
            if state.observer.logging_status().rows >= 1 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        state.shutdown();

        let csv_text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = csv_text.lines().collect();
        assert!(lines.len() >= 2);
        let cols: Vec<&str> = lines[1].split(',').collect();
        assert_eq!(cols.len(), CSV_COLUMNS.len());
        assert!(!cols[CSV_COLUMNS.len() - 4].is_empty(), "ic_hit_est_pct");
        assert!(
            !cols[CSV_COLUMNS.len() - 3].is_empty(),
            "ic_hit_lower_bound_pct"
        );
        assert_eq!(cols[CSV_COLUMNS.len() - 2], "15.00");
        assert_eq!(cols[CSV_COLUMNS.len() - 1], "5.00");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn counters_enable_uses_detected_slot_and_reports_via_observer_live() {
        use crate::counters_enable::{
            ChildPoll, CountersEnableState, PkexecLaunchSpec, ProcessSpawner, SpawnedChild,
            build_pkexec_launch_spec,
        };

        struct StubChild {
            code: Option<i32>,
        }
        impl SpawnedChild for StubChild {
            fn try_poll(&mut self) -> io::Result<ChildPoll> {
                Ok(ChildPoll::Exited(self.code))
            }
            fn wait_for_exit(&mut self) {}
        }

        struct RecordingSpawner {
            specs: Arc<Mutex<Vec<PkexecLaunchSpec>>>,
            code: Option<i32>,
        }
        impl ProcessSpawner for RecordingSpawner {
            fn spawn(
                &self,
                spec: &PkexecLaunchSpec,
                _log_path: Option<&std::path::Path>,
            ) -> io::Result<Box<dyn SpawnedChild>> {
                self.specs.lock().unwrap().push(spec.clone());
                Ok(Box::new(StubChild { code: self.code }))
            }
        }

        let root = scratch_dir("enable-cmd");
        let log_dir = root.join("logs");
        let proc_dir = root.join("proc");
        fs::create_dir_all(&proc_dir).unwrap();
        let clock = TestClock::new(1_700_000_000_000);
        let (sysfs, _busy) = FakeSysfs::new(40);
        let (mmr, _counters_mmr) = FakeMmr::new();
        let logger = CsvLogger::with_caps_and_clock(
            log_dir.clone(),
            10 * 1024 * 1024,
            50 * 1024 * 1024,
            Box::new(fixed_offset(0)),
        );
        let observer = Arc::new(
            GpuObserver::spawn_with_backends(
                Box::new(sysfs),
                Box::new(mmr),
                clock.clone(),
                logger,
                10,
            )
            .unwrap(),
        );
        let specs = Arc::new(Mutex::new(Vec::new()));
        let spawner = Arc::new(RecordingSpawner {
            specs: Arc::clone(&specs),
            code: Some(126),
        });
        let counters = Arc::new(CountersClient::detached(clock.clone()));
        let enable_mgr = Arc::new(CountersEnableManager::with_test_hooks(
            root.join("missing.sock"),
            spawner,
            Arc::new(|| false),
            Arc::new(|| false),
            None,
            Duration::from_secs(2),
            Duration::from_millis(5),
        ));
        let state = AppState::with_components_and_counters_enable(
            observer,
            counters,
            enable_mgr,
            Arc::new(StaticProbe),
            proc_dir,
            Some(log_dir),
            clock,
        );

        let initial = state.observer_live(None, true, false);
        match initial {
            ObserverLiveReply::Live {
                counters_status, ..
            } => assert_eq!(counters_status.state, CountersEnableState::Absent),
            ObserverLiveReply::Paused { .. } => panic!("expected live reply"),
        }

        let started = state.counters_enable();
        assert_eq!(started.state, CountersEnableState::Starting);

        // Wait for watcher to report cancelled (126) through observer_live.
        let mut saw_cancelled = false;
        for _ in 0..80 {
            if let ObserverLiveReply::Live {
                counters_status, ..
            } = state.observer_live(None, true, false)
                && counters_status.state == CountersEnableState::Cancelled
            {
                saw_cancelled = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_cancelled,
            "observer_live should report cancelled on 126"
        );

        let recorded = specs.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0], build_pkexec_launch_spec(TEST_SLOT).unwrap());

        state.shutdown();
        let _ = fs::remove_dir_all(&root);
    }
}
