//! Read-only GPU observer core shared by the `gpu-observer` desktop app
//! (and later `home-server-dashboard`).
//!
//! Only `gpu_mmr` opens `/dev/dri/renderD*` (strictly `O_RDONLY | O_CLOEXEC | O_NONBLOCK`),
//! and only issues `DRM_IOCTL_AMDGPU_INFO` with `AMDGPU_INFO_READ_MMR_REG`
//! (closed 9-register GFX12 allowlist) or `AMDGPU_INFO_DEV_INFO` (chip layout
//! while the node is already open).

pub mod clock;
pub mod fdinfo;
pub mod gpu_mmr;
pub mod gpu_table;
pub mod observer;

pub use clock::{Date, DayClock, LibcClock, Millis, ZoneClock, fixed_offset, now_millis};
pub use fdinfo::{
    ClientEngine, GpuProcess, MIN_LISTED_BYTES, ProcessTracker, Rate, RateState, VramClient,
    active_slots, collect_processes, collect_processes_for_slot, parse_fdinfo,
};
pub use gpu_mmr::{
    ChipLayout, DecodedSample, DecodedSe, DecodedUnits, DiscoveryResult, DrmAmdgpuInfoDevice,
    Gfx12MmrReader, Gfx12Target, MmrError, RawGfx12Sample, SePercentages, UnitPercentages,
    WindowAccumulator, decode_dev_info, decode_sample, decode_se, discover_gfx12,
    is_valid_render_node_name,
};
pub use observer::{
    ACTIVE_BUSY_THRESHOLD, ActivitySignals, BoardTelemetry, CSV_COLUMNS, CardInfo,
    CounterCsvProvider, CounterCsvValues, CsvLogger, DEFAULT_MAX_FILE_BYTES,
    DEFAULT_MAX_FOLDER_BYTES, ERROR_BACKOFF_MS, FORCE_ON_AUTO_REVERT_MS, GateAction, GateInput,
    GateState, GfxOffGate, GpuObserver, HOLD_OFF_MS, KFD_REFRESH_INTERVAL_MS, LiveResponse,
    LogError, LoggingStatus, MATRIX_NOTE, MAX_FRAMES_PER_POLL, MMR_INNER_INTERVAL_MS,
    MMR_SAMPLES_PER_FRAME, MmrBackend, MmrState, OBSERVER_SCHEMA_VERSION, ObserverClock,
    ObserverControlState, ObserverEngine, ObserverFrame, ObserverMode, RING_CAPACITY,
    RealMmrBackend, SAMPLE_PERIOD_MS, SysfsBackend, SystemObserverClock, VIEWER_LEASE_MS,
    default_log_dir, default_log_dir_for, is_valid_slot,
};
