//! Hardware register backend trait, 500 ms stall watchdog wrapper, and RAII
//! counter session with guaranteed restore on every exit path (including panic).

use std::time::{Duration, Instant};

use crate::allowlist::{
    REG_CP_PERFMON_CNTL_1, REG_EA_SE_PERFCOUNTER0_HI, REG_EA_SE_PERFCOUNTER0_LO,
    REG_EA_SE_PERFCOUNTER0_SELECT, REG_EA_SE_PERFCOUNTER0_SELECT1, REG_EA_SE_PERFCOUNTER1_HI,
    REG_EA_SE_PERFCOUNTER1_LO, REG_EA_SE_PERFCOUNTER1_SELECT, REG_RLC_CGTT_MGCG_OVERRIDE,
    REG_RLC_PERFMON_CNTL, lookup_read, lookup_write,
};
use crate::debugfs::{GfxOffDevice, Regs2Device};
use crate::ioctl::{GRBM_BROADCAST, Regs2IocDataV2};
use crate::protocol::scale_multiplex_bytes;

pub const DEFAULT_WATCHDOG_TIMEOUT: Duration = Duration::from_millis(500);

/// `RLC_CGTT_MGCG_OVERRIDE` bit 10 un-gates perfmon clock in normal `auto` mode.
pub const MGCG_PERFMON_OVERRIDE_BIT: u32 = 1 << 10;

pub const CP_PERFMON_DISABLE_RESET: u32 = 0x0000_0000;
pub const CP_PERFMON_START: u32 = 0x0000_0001;
/// Stop counting (bit 1) + sample into shadow registers (bit 10, self-clearing).
pub const CP_PERFMON_STOP_SAMPLE: u32 = 0x0000_0402;

/// Proven GFX12 (`GC 12.0.1`) idle/disabled defaults for `GC_EA_SE_PERFCOUNTER*_SELECT`.
pub const DEFAULT_EA_SE_SELECT0: u32 = 0x000F_FFFF;
pub const DEFAULT_EA_SE_SELECT0_1: u32 = 0x000F_FFFF;
pub const DEFAULT_EA_SE_SELECT1: u32 = 0x0000_03FF;

/// Number of global `GC_EA_SE` instances summed per readout (`0..32`).
pub const EA_SE_GLOBAL_INSTANCES: u32 = 32;

/// `GC_EA_SE` event IDs proven on RX 9070 XT (`GC 12.0.1`).
pub const EVENT_EA_SE_IO_RD_SIZE_REQ: u32 = 1;
pub const EVENT_EA_SE_IO_WR_SIZE_REQ: u32 = 2;
pub const EVENT_EA_SE_DRAM_RD_SIZE_REQ: u32 = 3;
pub const EVENT_EA_SE_DRAM_WR_SIZE_REQ: u32 = 4;

/// Low 10-bit `PERF_SEL` mask in `GC_EA_SE_PERFCOUNTER*_SELECT`.
const EA_SE_PERF_SEL_MASK: u32 = 0x0000_03FF;

/// Alternating counter pairs measured by `gpu-counters serve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterPair {
    /// L2 -> fabric read/write bytes (`GC_EA_SE` events 3 and 4).
    L2Fabric,
    /// Shader-side PCIe read/write bytes (`GC_EA_SE` events 1 and 2).
    PcieShader,
}

impl CounterPair {
    pub fn events(self) -> (u32, u32) {
        match self {
            Self::L2Fabric => (EVENT_EA_SE_DRAM_RD_SIZE_REQ, EVENT_EA_SE_DRAM_WR_SIZE_REQ),
            Self::PcieShader => (EVENT_EA_SE_IO_RD_SIZE_REQ, EVENT_EA_SE_IO_WR_SIZE_REQ),
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::L2Fabric => Self::PcieShader,
            Self::PcieShader => Self::L2Fabric,
        }
    }
}

/// Low-level hardware register + GFXOFF access abstraction (implemented by
/// debugfs for real cards and by an in-memory fake for tests).
pub trait HardwareBackend {
    fn read_u32(&mut self, byte_offset: u32, state: &Regs2IocDataV2) -> Result<u32, String>;
    fn write_u32(
        &mut self,
        byte_offset: u32,
        value: u32,
        state: &Regs2IocDataV2,
    ) -> Result<(u32, u32), String>;
    fn set_gfxoff_enabled(&mut self, enabled: bool) -> Result<(), String>;
}

/// Real `amdgpu` debugfs backend (`amdgpu_regs2` + `amdgpu_gfxoff`).
pub struct RealHardwareBackend {
    regs: Regs2Device,
    gfxoff: GfxOffDevice,
}

impl RealHardwareBackend {
    pub fn open_for_slot(slot: &str) -> Result<Self, String> {
        let regs = Regs2Device::open_for_slot(slot, true)?;
        let gfxoff = GfxOffDevice::open_for_slot(slot)?;
        Ok(Self { regs, gfxoff })
    }
}

impl HardwareBackend for RealHardwareBackend {
    fn read_u32(&mut self, byte_offset: u32, state: &Regs2IocDataV2) -> Result<u32, String> {
        self.regs.read_u32(byte_offset, state)
    }

    fn write_u32(
        &mut self,
        byte_offset: u32,
        value: u32,
        state: &Regs2IocDataV2,
    ) -> Result<(u32, u32), String> {
        self.regs.write_u32(byte_offset, value, state)
    }

    fn set_gfxoff_enabled(&mut self, enabled: bool) -> Result<(), String> {
        self.gfxoff.set_enabled(enabled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    /// Another profiler or tool is using or modified the perfmon registers.
    Conflict(String),
    /// A register or GFXOFF access took longer than the watchdog limit (500 ms).
    Watchdog(String),
    /// Any other hardware / IO / allowlist error.
    Io(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict(m) | Self::Watchdog(m) | Self::Io(m) => f.write_str(m),
        }
    }
}

/// Snapshot of original register values saved before arming, restored on sleep/exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedRegisters {
    pub cp_perfmon_cntl_1: u32,
    pub rlc_cgtt_mgcg_override: u32,
    pub ea_se_select0: u32,
    pub ea_se_select0_1: u32,
    pub ea_se_select1: u32,
}

/// Expected post-programming readback values for the active counting window.
/// On GFX12, writing `GC_EA_SE_PERFCOUNTER0_SELECT` mirrors bits `[9:0]` into
/// `[19:10]` (e.g. writing `0x3` reads back `0x00000c03`), so we record the
/// exact readback after programming and verify it has not changed at window end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgrammedWindow {
    pub pair: CounterPair,
    pub expected_sel0: u32,
    pub expected_sel0_1: u32,
    pub expected_sel1: u32,
}

fn broadcast_state() -> Regs2IocDataV2 {
    Regs2IocDataV2::with_grbm(GRBM_BROADCAST, GRBM_BROADCAST, GRBM_BROADCAST)
}

/// Stateful hardware session managing GFXOFF hold/release, register save/restore,
/// per-operation watchdog timing, and per-window programming/conflict checks.
///
/// `Drop` always performs best-effort restore and GFXOFF release, including during
/// stack unwinding from a panic.
pub struct CounterSession<B: HardwareBackend> {
    backend: B,
    watchdog: Duration,
    gfxoff_held: bool,
    armed: bool,
    saved: Option<SavedRegisters>,
}

impl<B: HardwareBackend> CounterSession<B> {
    pub fn new(backend: B, watchdog: Duration) -> Self {
        Self {
            backend,
            watchdog,
            gfxoff_held: false,
            armed: false,
            saved: None,
        }
    }

    pub fn is_armed(&self) -> bool {
        self.armed
    }

    pub fn is_gfxoff_held(&self) -> bool {
        self.gfxoff_held
    }

    pub fn saved(&self) -> Option<SavedRegisters> {
        self.saved
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    fn timed_read(
        &mut self,
        byte_offset: u32,
        state: &Regs2IocDataV2,
    ) -> Result<u32, SessionError> {
        lookup_read(byte_offset).map_err(SessionError::Io)?;
        let start = Instant::now();
        let res = self.backend.read_u32(byte_offset, state);
        let elapsed = start.elapsed();
        if elapsed > self.watchdog {
            return Err(SessionError::Watchdog(format!(
                "watchdog: read 0x{byte_offset:05x} took {} ms (limit {} ms)",
                elapsed.as_millis(),
                self.watchdog.as_millis()
            )));
        }
        res.map_err(SessionError::Io)
    }

    fn timed_write(
        &mut self,
        byte_offset: u32,
        value: u32,
        state: &Regs2IocDataV2,
    ) -> Result<(u32, u32), SessionError> {
        lookup_write(byte_offset).map_err(SessionError::Io)?;
        let start = Instant::now();
        let res = self.backend.write_u32(byte_offset, value, state);
        let elapsed = start.elapsed();
        if elapsed > self.watchdog {
            return Err(SessionError::Watchdog(format!(
                "watchdog: write 0x{byte_offset:05x}=0x{value:08x} took {} ms (limit {} ms)",
                elapsed.as_millis(),
                self.watchdog.as_millis()
            )));
        }
        res.map_err(SessionError::Io)
    }

    fn timed_gfxoff(&mut self, enabled: bool) -> Result<(), SessionError> {
        let start = Instant::now();
        let res = self.backend.set_gfxoff_enabled(enabled);
        let elapsed = start.elapsed();
        if res.is_ok() {
            self.gfxoff_held = !enabled;
        }
        if elapsed > self.watchdog {
            return Err(SessionError::Watchdog(format!(
                "watchdog: gfxoff enabled={enabled} took {} ms (limit {} ms)",
                elapsed.as_millis(),
                self.watchdog.as_millis()
            )));
        }
        res.map_err(SessionError::Io)
    }

    /// Reads and validates idle counter register state (requires GFXOFF held).
    fn read_and_validate_idle_registers(&mut self) -> Result<SavedRegisters, SessionError> {
        let global = Regs2IocDataV2::global();
        let bcast = broadcast_state();

        let cp = self.timed_read(REG_CP_PERFMON_CNTL_1, &global)?;
        if cp != 0 {
            return Err(SessionError::Conflict(format!(
                "CP_PERFMON_CNTL_1 is 0x{cp:08x} (expected 0x00000000; another profiler active?)"
            )));
        }

        let rlc = self.timed_read(REG_RLC_PERFMON_CNTL, &global)?;
        if rlc != 0 {
            return Err(SessionError::Conflict(format!(
                "RLC_PERFMON_CNTL is 0x{rlc:08x} (expected 0x00000000; another profiler active?)"
            )));
        }

        let mgcg = self.timed_read(REG_RLC_CGTT_MGCG_OVERRIDE, &global)?;
        if mgcg == 0xFFFF_FFFF {
            return Err(SessionError::Io(
                "RLC_CGTT_MGCG_OVERRIDE read back 0xffffffff (GPU unavailable or GFXOFF active)"
                    .to_string(),
            ));
        }

        let sel0 = self.timed_read(REG_EA_SE_PERFCOUNTER0_SELECT, &bcast)?;
        let sel0_1 = self.timed_read(REG_EA_SE_PERFCOUNTER0_SELECT1, &bcast)?;
        let sel1 = self.timed_read(REG_EA_SE_PERFCOUNTER1_SELECT, &bcast)?;

        let expected = self.saved.map_or(
            (
                DEFAULT_EA_SE_SELECT0,
                DEFAULT_EA_SE_SELECT0_1,
                DEFAULT_EA_SE_SELECT1,
            ),
            |s| (s.ea_se_select0, s.ea_se_select0_1, s.ea_se_select1),
        );

        if sel0 != expected.0 {
            return Err(SessionError::Conflict(format!(
                "GC_EA_SE_PERFCOUNTER0_SELECT is 0x{sel0:08x} (expected default 0x{:08x}; another profiler active?)",
                expected.0
            )));
        }
        if sel0_1 != expected.1 {
            return Err(SessionError::Conflict(format!(
                "GC_EA_SE_PERFCOUNTER0_SELECT1 is 0x{sel0_1:08x} (expected default 0x{:08x}; another profiler active?)",
                expected.1
            )));
        }
        if sel1 != expected.2 {
            return Err(SessionError::Conflict(format!(
                "GC_EA_SE_PERFCOUNTER1_SELECT is 0x{sel1:08x} (expected default 0x{:08x}; another profiler active?)",
                expected.2
            )));
        }

        Ok(SavedRegisters {
            cp_perfmon_cntl_1: cp,
            rlc_cgtt_mgcg_override: mgcg,
            ea_se_select0: sel0,
            ea_se_select0_1: sel0_1,
            ea_se_select1: sel1,
        })
    }

    /// Startup check: holds GFXOFF briefly, verifies no other profiler owns the
    /// counters, saves initial defaults, and immediately releases GFXOFF so the
    /// GPU can sleep until a client connects.
    pub fn probe_and_save_initial(&mut self) -> Result<SavedRegisters, SessionError> {
        self.timed_gfxoff(false)?;
        let probe_res = self.read_and_validate_idle_registers();
        let release_res = self.timed_gfxoff(true);
        let saved = probe_res?;
        release_res?;
        self.saved = Some(saved);
        Ok(saved)
    }

    /// Arms counting when a client connects: holds GFXOFF, re-checks idle
    /// registers for conflicts, refreshes saved `RLC_CGTT_MGCG_OVERRIDE`, and
    /// sets bit 10 (`0x400`) to un-gate counter clocks in `auto` mode.
    pub fn arm(&mut self) -> Result<(), SessionError> {
        if self.armed {
            return Ok(());
        }
        self.timed_gfxoff(false)?;
        let fresh = match self.read_and_validate_idle_registers() {
            Ok(s) => s,
            Err(e) => {
                let _ = self.disarm_and_release();
                return Err(e);
            }
        };
        self.saved = Some(fresh);

        // Mark armed before modifying MGCG so even a watchdog/error mid-write
        // triggers a full restore in disarm_and_release / Drop.
        self.armed = true;
        let global = Regs2IocDataV2::global();
        let target_mgcg = fresh.rlc_cgtt_mgcg_override | MGCG_PERFMON_OVERRIDE_BIT;
        if let Err(e) = self.timed_write(REG_RLC_CGTT_MGCG_OVERRIDE, target_mgcg, &global) {
            let _ = self.disarm_and_release();
            return Err(e);
        }
        Ok(())
    }

    /// Programs `GC_EA_SE` counters 0 & 1 for `pair`, resets and starts counting.
    pub fn start_window(&mut self, pair: CounterPair) -> Result<ProgrammedWindow, SessionError> {
        let global = Regs2IocDataV2::global();
        let bcast = broadcast_state();
        let (event_a, event_b) = pair.events();

        self.timed_write(REG_CP_PERFMON_CNTL_1, CP_PERFMON_DISABLE_RESET, &global)?;

        let (_, sel0_rb) = self.timed_write(REG_EA_SE_PERFCOUNTER0_SELECT, event_a, &bcast)?;
        if (sel0_rb & EA_SE_PERF_SEL_MASK) != event_a {
            return Err(SessionError::Conflict(format!(
                "GC_EA_SE_PERFCOUNTER0_SELECT readback 0x{sel0_rb:08x} did not match event {event_a}"
            )));
        }

        let (_, sel0_1_rb) = self.timed_write(REG_EA_SE_PERFCOUNTER0_SELECT1, 0, &bcast)?;
        if sel0_1_rb != 0 {
            return Err(SessionError::Conflict(format!(
                "GC_EA_SE_PERFCOUNTER0_SELECT1 readback 0x{sel0_1_rb:08x} (expected 0x00000000)"
            )));
        }

        let (_, sel1_rb) = self.timed_write(REG_EA_SE_PERFCOUNTER1_SELECT, event_b, &bcast)?;
        if (sel1_rb & EA_SE_PERF_SEL_MASK) != event_b {
            return Err(SessionError::Conflict(format!(
                "GC_EA_SE_PERFCOUNTER1_SELECT readback 0x{sel1_rb:08x} did not match event {event_b}"
            )));
        }

        let (_, cp_rb) = self.timed_write(REG_CP_PERFMON_CNTL_1, CP_PERFMON_START, &global)?;
        if cp_rb != CP_PERFMON_START {
            return Err(SessionError::Conflict(format!(
                "CP_PERFMON_CNTL_1 readback 0x{cp_rb:08x} after start (expected 0x00000001)"
            )));
        }

        Ok(ProgrammedWindow {
            pair,
            expected_sel0: sel0_rb,
            expected_sel0_1: sel0_1_rb,
            expected_sel1: sel1_rb,
        })
    }

    /// Checks for register conflicts, stops+samples counters (`CP = 0x402`),
    /// sums all 32 global instances of counters 0 and 1, and returns
    /// multiplex-scaled bytes `(counter0_bytes, counter1_bytes)`.
    pub fn finish_window(&mut self, pw: &ProgrammedWindow) -> Result<(u64, u64), SessionError> {
        let global = Regs2IocDataV2::global();
        let bcast = broadcast_state();

        let cp_before = self.timed_read(REG_CP_PERFMON_CNTL_1, &global)?;
        if cp_before != CP_PERFMON_START {
            return Err(SessionError::Conflict(format!(
                "CP_PERFMON_CNTL_1 changed during window: expected 0x{:08x}, got 0x{cp_before:08x}",
                CP_PERFMON_START
            )));
        }

        self.timed_write(REG_CP_PERFMON_CNTL_1, CP_PERFMON_STOP_SAMPLE, &global)?;

        let rlc = self.timed_read(REG_RLC_PERFMON_CNTL, &global)?;
        if rlc != 0 {
            return Err(SessionError::Conflict(format!(
                "RLC_PERFMON_CNTL changed during window: expected 0x00000000, got 0x{rlc:08x}"
            )));
        }

        let sel0 = self.timed_read(REG_EA_SE_PERFCOUNTER0_SELECT, &bcast)?;
        if sel0 != pw.expected_sel0 {
            return Err(SessionError::Conflict(format!(
                "GC_EA_SE_PERFCOUNTER0_SELECT changed during window: expected 0x{:08x}, got 0x{sel0:08x}",
                pw.expected_sel0
            )));
        }

        let sel0_1 = self.timed_read(REG_EA_SE_PERFCOUNTER0_SELECT1, &bcast)?;
        if sel0_1 != pw.expected_sel0_1 {
            return Err(SessionError::Conflict(format!(
                "GC_EA_SE_PERFCOUNTER0_SELECT1 changed during window: expected 0x{:08x}, got 0x{sel0_1:08x}",
                pw.expected_sel0_1
            )));
        }

        let sel1 = self.timed_read(REG_EA_SE_PERFCOUNTER1_SELECT, &bcast)?;
        if sel1 != pw.expected_sel1 {
            return Err(SessionError::Conflict(format!(
                "GC_EA_SE_PERFCOUNTER1_SELECT changed during window: expected 0x{:08x}, got 0x{sel1:08x}",
                pw.expected_sel1
            )));
        }

        let mut sum_c0: u128 = 0;
        let mut sum_c1: u128 = 0;

        for inst in 0..EA_SE_GLOBAL_INSTANCES {
            let state = Regs2IocDataV2::with_grbm(GRBM_BROADCAST, GRBM_BROADCAST, inst);

            let c0_lo = self.timed_read(REG_EA_SE_PERFCOUNTER0_LO, &state)?;
            let c0_hi = self.timed_read(REG_EA_SE_PERFCOUNTER0_HI, &state)?;
            let c0 = u64::from(c0_lo) | (u64::from(c0_hi) << 32);
            sum_c0 = sum_c0.saturating_add(u128::from(c0));

            let c1_lo = self.timed_read(REG_EA_SE_PERFCOUNTER1_LO, &state)?;
            let c1_hi = self.timed_read(REG_EA_SE_PERFCOUNTER1_HI, &state)?;
            let c1 = u64::from(c1_lo) | (u64::from(c1_hi) << 32);
            sum_c1 = sum_c1.saturating_add(u128::from(c1));
        }

        Ok((scale_multiplex_bytes(sum_c0), scale_multiplex_bytes(sum_c1)))
    }

    /// Restores every modified register in safe order (stop CP, restore SELECT0,
    /// SELECT0_1 after SELECT0, SELECT1, restore MGCG, then release GFXOFF).
    /// Attempts every step even if an earlier write fails.
    pub fn disarm_and_release(&mut self) -> Result<(), String> {
        let mut errors: Vec<String> = Vec::new();
        let global = Regs2IocDataV2::global();
        let bcast = broadcast_state();

        if self.armed {
            if let Some(saved) = self.saved {
                // 1. Stop counting first.
                if let Err(e) =
                    self.backend
                        .write_u32(REG_CP_PERFMON_CNTL_1, saved.cp_perfmon_cntl_1, &global)
                {
                    errors.push(format!("restore CP_PERFMON_CNTL_1: {e}"));
                }
                // 2. Restore SELECT0 before SELECT0_1 (GFX12 mirrors writes to SELECT0 into SELECT0_1).
                if let Err(e) = self.backend.write_u32(
                    REG_EA_SE_PERFCOUNTER0_SELECT,
                    saved.ea_se_select0,
                    &bcast,
                ) {
                    errors.push(format!("restore GC_EA_SE_PERFCOUNTER0_SELECT: {e}"));
                }
                if let Err(e) = self.backend.write_u32(
                    REG_EA_SE_PERFCOUNTER0_SELECT1,
                    saved.ea_se_select0_1,
                    &bcast,
                ) {
                    errors.push(format!("restore GC_EA_SE_PERFCOUNTER0_SELECT1: {e}"));
                }
                if let Err(e) = self.backend.write_u32(
                    REG_EA_SE_PERFCOUNTER1_SELECT,
                    saved.ea_se_select1,
                    &bcast,
                ) {
                    errors.push(format!("restore GC_EA_SE_PERFCOUNTER1_SELECT: {e}"));
                }
                // 3. Restore MGCG clock-gating override after perfmon writes finish.
                if let Err(e) = self.backend.write_u32(
                    REG_RLC_CGTT_MGCG_OVERRIDE,
                    saved.rlc_cgtt_mgcg_override,
                    &global,
                ) {
                    errors.push(format!("restore RLC_CGTT_MGCG_OVERRIDE: {e}"));
                }
            }
            self.armed = false;
        }

        // 4. Release GFXOFF last.
        if self.gfxoff_held {
            if let Err(e) = self.backend.set_gfxoff_enabled(true) {
                errors.push(format!("release GFXOFF: {e}"));
            }
            self.gfxoff_held = false;
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl<B: HardwareBackend> Drop for CounterSession<B> {
    fn drop(&mut self) {
        if self.armed || self.gfxoff_held {
            let _ = self.disarm_and_release();
        }
    }
}

#[cfg(test)]
pub mod test_support {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum FakeOp {
        GfxOff { enabled: bool },
        Read { offset: u32, inst: u32 },
        Write { offset: u32, value: u32 },
    }

    #[derive(Debug)]
    pub struct FakeState {
        pub regs: HashMap<u32, u32>,
        /// Per-pair counter values `(c0_per_instance, c1_per_instance)` indexed by `0..32`.
        pub l2_counts: [(u64, u64); 32],
        pub pcie_counts: [(u64, u64); 32],
        pub gfxoff_enabled: bool,
        pub ops: Vec<FakeOp>,
        /// Optional hook executed when `CP_PERFMON_CNTL_1 = 1` is written (to simulate
        /// another profiler stomping a register mid-window).
        pub on_start_stomp: Option<(u32, u32)>,
        /// Optional artificial delay on a specific register offset to test watchdog.
        pub stall_on_offset: Option<(u32, Duration)>,
        /// Simulate real GFX12 mirroring on `GC_EA_SE_PERFCOUNTER0_SELECT`.
        pub emulate_gfx12_mirror: bool,
    }

    impl Default for FakeState {
        fn default() -> Self {
            let mut regs = HashMap::new();
            regs.insert(REG_CP_PERFMON_CNTL_1, 0x0000_0000);
            regs.insert(REG_RLC_PERFMON_CNTL, 0x0000_0000);
            regs.insert(REG_RLC_CGTT_MGCG_OVERRIDE, 0x0000_0040);
            regs.insert(REG_EA_SE_PERFCOUNTER0_SELECT, DEFAULT_EA_SE_SELECT0);
            regs.insert(REG_EA_SE_PERFCOUNTER0_SELECT1, DEFAULT_EA_SE_SELECT0_1);
            regs.insert(REG_EA_SE_PERFCOUNTER1_SELECT, DEFAULT_EA_SE_SELECT1);

            let mut l2_counts = [(0u64, 0u64); 32];
            let mut pcie_counts = [(0u64, 0u64); 32];
            for i in 0..32 {
                l2_counts[i] = (1000, 500);
                pcie_counts[i] = (200, 100);
            }

            Self {
                regs,
                l2_counts,
                pcie_counts,
                gfxoff_enabled: true,
                ops: Vec::new(),
                on_start_stomp: None,
                stall_on_offset: None,
                emulate_gfx12_mirror: true,
            }
        }
    }

    /// Shareable fake register backend so tests can inspect register state and
    /// operation history after `CounterSession` drops or while a server runs.
    #[derive(Clone)]
    pub struct FakeBackend {
        pub state: Arc<Mutex<FakeState>>,
    }

    impl Default for FakeBackend {
        fn default() -> Self {
            Self {
                state: Arc::new(Mutex::new(FakeState::default())),
            }
        }
    }

    impl FakeBackend {
        pub fn new() -> Self {
            Self::default()
        }
    }

    impl HardwareBackend for FakeBackend {
        fn read_u32(&mut self, byte_offset: u32, state: &Regs2IocDataV2) -> Result<u32, String> {
            let delay = {
                let st = self.state.lock().unwrap();
                st.stall_on_offset
                    .filter(|(off, _)| *off == byte_offset)
                    .map(|(_, d)| d)
            };
            if let Some(d) = delay {
                std::thread::sleep(d);
            }

            let mut st = self.state.lock().unwrap();
            st.ops.push(FakeOp::Read {
                offset: byte_offset,
                inst: state.grbm.instance,
            });

            let inst = state.grbm.instance as usize;
            let sel0_event = st
                .regs
                .get(&REG_EA_SE_PERFCOUNTER0_SELECT)
                .copied()
                .unwrap_or(0)
                & EA_SE_PERF_SEL_MASK;
            let counts = if sel0_event == EVENT_EA_SE_DRAM_RD_SIZE_REQ {
                &st.l2_counts
            } else if sel0_event == EVENT_EA_SE_IO_RD_SIZE_REQ {
                &st.pcie_counts
            } else {
                &[(0u64, 0u64); 32]
            };

            let val = match byte_offset {
                REG_EA_SE_PERFCOUNTER0_LO if inst < 32 => counts[inst].0 as u32,
                REG_EA_SE_PERFCOUNTER0_HI if inst < 32 => (counts[inst].0 >> 32) as u32,
                REG_EA_SE_PERFCOUNTER1_LO if inst < 32 => counts[inst].1 as u32,
                REG_EA_SE_PERFCOUNTER1_HI if inst < 32 => (counts[inst].1 >> 32) as u32,
                _ => st.regs.get(&byte_offset).copied().unwrap_or(0),
            };
            Ok(val)
        }

        fn write_u32(
            &mut self,
            byte_offset: u32,
            value: u32,
            _state: &Regs2IocDataV2,
        ) -> Result<(u32, u32), String> {
            let delay = {
                let st = self.state.lock().unwrap();
                st.stall_on_offset
                    .filter(|(off, _)| *off == byte_offset)
                    .map(|(_, d)| d)
            };
            if let Some(d) = delay {
                std::thread::sleep(d);
            }

            let mut st = self.state.lock().unwrap();
            st.ops.push(FakeOp::Write {
                offset: byte_offset,
                value,
            });
            let old = st.regs.get(&byte_offset).copied().unwrap_or(0);

            let stored = if byte_offset == REG_CP_PERFMON_CNTL_1 && value == CP_PERFMON_STOP_SAMPLE
            {
                // Bit 10 (SAMPLE_ENABLE) is self-clearing on hardware.
                0x0000_0002
            } else if byte_offset == REG_EA_SE_PERFCOUNTER0_SELECT
                && st.emulate_gfx12_mirror
                && value != DEFAULT_EA_SE_SELECT0
            {
                let lo = value & EA_SE_PERF_SEL_MASK;
                let mirrored = lo | (lo << 10);
                // GFX12 also aliases writes to SELECT0 into SELECT0_1.
                st.regs.insert(REG_EA_SE_PERFCOUNTER0_SELECT1, mirrored);
                mirrored
            } else {
                if byte_offset == REG_EA_SE_PERFCOUNTER0_SELECT && st.emulate_gfx12_mirror {
                    st.regs.insert(REG_EA_SE_PERFCOUNTER0_SELECT1, value);
                }
                value
            };

            st.regs.insert(byte_offset, stored);

            if byte_offset == REG_CP_PERFMON_CNTL_1
                && value == CP_PERFMON_START
                && let Some((stomp_off, stomp_val)) = st.on_start_stomp.take()
            {
                st.regs.insert(stomp_off, stomp_val);
            }

            Ok((old, stored))
        }

        fn set_gfxoff_enabled(&mut self, enabled: bool) -> Result<(), String> {
            let mut st = self.state.lock().unwrap();
            st.gfxoff_enabled = enabled;
            st.ops.push(FakeOp::GfxOff { enabled });
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeBackend, FakeOp};
    use super::*;

    #[test]
    fn probe_refuses_dirty_cp_rlc_or_select_registers_and_releases_gfxoff() {
        for (off, bad_val, label) in [
            (REG_CP_PERFMON_CNTL_1, 1, "CP_PERFMON_CNTL_1"),
            (REG_RLC_PERFMON_CNTL, 1, "RLC_PERFMON_CNTL"),
            (
                REG_EA_SE_PERFCOUNTER0_SELECT,
                0x0000_0c03,
                "GC_EA_SE_PERFCOUNTER0_SELECT",
            ),
            (
                REG_EA_SE_PERFCOUNTER0_SELECT1,
                0x0000_0000,
                "GC_EA_SE_PERFCOUNTER0_SELECT1",
            ),
            (
                REG_EA_SE_PERFCOUNTER1_SELECT,
                0x0000_0004,
                "GC_EA_SE_PERFCOUNTER1_SELECT",
            ),
        ] {
            let fb = FakeBackend::new();
            fb.state.lock().unwrap().regs.insert(off, bad_val);
            let mut sess = CounterSession::new(fb.clone(), DEFAULT_WATCHDOG_TIMEOUT);
            let err = sess.probe_and_save_initial().unwrap_err();
            assert!(
                matches!(err, SessionError::Conflict(ref m) if m.contains(label)),
                "expected conflict on {label}, got {err:?}"
            );
            assert!(
                fb.state.lock().unwrap().gfxoff_enabled,
                "GFXOFF must be released after probe refusal for {label}"
            );
            assert!(!sess.is_gfxoff_held());
        }
    }

    #[test]
    fn windows_alternate_with_gfx12_mirroring_and_exact_multiplex_scaling() {
        let fb = FakeBackend::new();
        {
            let mut st = fb.state.lock().unwrap();
            // Put non-zero upper 32-bit values in instance 0 to verify 64-bit LO+HI assembly.
            st.l2_counts = [(0, 0); 32];
            st.l2_counts[0] = ((1u64 << 32) + 10, 50);
            st.l2_counts[31] = (20, 100);
            st.pcie_counts = [(0, 0); 32];
            st.pcie_counts[5] = (500, 250);
        }

        let mut sess = CounterSession::new(fb.clone(), DEFAULT_WATCHDOG_TIMEOUT);
        sess.probe_and_save_initial().unwrap();
        assert!(fb.state.lock().unwrap().gfxoff_enabled);

        sess.arm().unwrap();
        assert!(!fb.state.lock().unwrap().gfxoff_enabled);
        assert_eq!(
            fb.state.lock().unwrap().regs[&REG_RLC_CGTT_MGCG_OVERRIDE],
            0x0000_0440
        );

        let pw_l2 = sess.start_window(CounterPair::L2Fabric).unwrap();
        // GFX12 mirrors 3 -> 0x00000c03 on SELECT0.
        assert_eq!(pw_l2.expected_sel0, 0x0000_0c03);
        assert_eq!(pw_l2.expected_sel0_1, 0);
        assert_eq!(pw_l2.expected_sel1, 4);
        let (l2_rd, l2_wr) = sess.finish_window(&pw_l2).unwrap();
        assert_eq!(l2_rd, (((1u64 << 32) + 30) * 32) * 2);
        assert_eq!(l2_wr, (150 * 32) * 2);

        let pw_pcie = sess.start_window(CounterPair::PcieShader).unwrap();
        assert_eq!(pw_pcie.expected_sel0, 0x0000_0401);
        assert_eq!(pw_pcie.expected_sel0_1, 0);
        assert_eq!(pw_pcie.expected_sel1, 2);
        let (pcie_rd, pcie_wr) = sess.finish_window(&pw_pcie).unwrap();
        assert_eq!(pcie_rd, (500 * 32) * 2);
        assert_eq!(pcie_wr, (250 * 32) * 2);

        sess.disarm_and_release().unwrap();
        let st = fb.state.lock().unwrap();
        assert!(st.gfxoff_enabled);
        assert_eq!(st.regs[&REG_CP_PERFMON_CNTL_1], 0x0000_0000);
        assert_eq!(st.regs[&REG_RLC_CGTT_MGCG_OVERRIDE], 0x0000_0040);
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
    }

    #[test]
    fn restore_order_stops_cp_restores_selects_then_mgcg_then_releases_gfxoff() {
        let fb = FakeBackend::new();
        let mut sess = CounterSession::new(fb.clone(), DEFAULT_WATCHDOG_TIMEOUT);
        sess.probe_and_save_initial().unwrap();
        sess.arm().unwrap();
        let pw = sess.start_window(CounterPair::L2Fabric).unwrap();
        sess.finish_window(&pw).unwrap();

        fb.state.lock().unwrap().ops.clear();
        sess.disarm_and_release().unwrap();

        let ops = fb.state.lock().unwrap().ops.clone();
        assert_eq!(
            ops,
            vec![
                FakeOp::Write {
                    offset: REG_CP_PERFMON_CNTL_1,
                    value: 0x0000_0000,
                },
                FakeOp::Write {
                    offset: REG_EA_SE_PERFCOUNTER0_SELECT,
                    value: DEFAULT_EA_SE_SELECT0,
                },
                FakeOp::Write {
                    offset: REG_EA_SE_PERFCOUNTER0_SELECT1,
                    value: DEFAULT_EA_SE_SELECT0_1,
                },
                FakeOp::Write {
                    offset: REG_EA_SE_PERFCOUNTER1_SELECT,
                    value: DEFAULT_EA_SE_SELECT1,
                },
                FakeOp::Write {
                    offset: REG_RLC_CGTT_MGCG_OVERRIDE,
                    value: 0x0000_0040,
                },
                FakeOp::GfxOff { enabled: true },
            ]
        );
    }

    #[test]
    fn drop_guard_restores_all_registers_and_releases_gfxoff_on_panic() {
        let fb = FakeBackend::new();
        let fb_for_panic = fb.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut sess = CounterSession::new(fb_for_panic, DEFAULT_WATCHDOG_TIMEOUT);
            sess.probe_and_save_initial().unwrap();
            sess.arm().unwrap();
            let _pw = sess.start_window(CounterPair::L2Fabric).unwrap();
            panic!("simulated panic while armed");
        }));
        assert!(result.is_err());

        let st = fb.state.lock().unwrap();
        assert!(st.gfxoff_enabled);
        assert_eq!(st.regs[&REG_CP_PERFMON_CNTL_1], 0x0000_0000);
        assert_eq!(st.regs[&REG_RLC_CGTT_MGCG_OVERRIDE], 0x0000_0040);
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
    }

    #[test]
    fn finish_window_detects_conflict_on_cp_rlc_or_select_change() {
        for (stomp_off, stomp_val, expected_msg) in [
            (REG_CP_PERFMON_CNTL_1, 0x0000_0000, "CP_PERFMON_CNTL_1"),
            (REG_RLC_PERFMON_CNTL, 0x0000_0001, "RLC_PERFMON_CNTL"),
            (
                REG_EA_SE_PERFCOUNTER0_SELECT,
                0x0000_0007,
                "GC_EA_SE_PERFCOUNTER0_SELECT",
            ),
            (
                REG_EA_SE_PERFCOUNTER0_SELECT1,
                0x0000_0005,
                "GC_EA_SE_PERFCOUNTER0_SELECT1",
            ),
            (
                REG_EA_SE_PERFCOUNTER1_SELECT,
                0x0000_0009,
                "GC_EA_SE_PERFCOUNTER1_SELECT",
            ),
        ] {
            let fb = FakeBackend::new();
            let mut sess = CounterSession::new(fb.clone(), DEFAULT_WATCHDOG_TIMEOUT);
            sess.probe_and_save_initial().unwrap();
            sess.arm().unwrap();
            let pw = sess.start_window(CounterPair::L2Fabric).unwrap();
            // Another profiler stomps the register mid-window.
            fb.state.lock().unwrap().regs.insert(stomp_off, stomp_val);
            let err = sess.finish_window(&pw).unwrap_err();
            assert!(
                matches!(err, SessionError::Conflict(ref m) if m.contains(expected_msg)),
                "expected conflict mentioning {expected_msg}, got {err:?}"
            );
            sess.disarm_and_release().unwrap();
        }
    }

    #[test]
    fn watchdog_triggers_when_register_access_exceeds_limit() {
        let fb = FakeBackend::new();
        let mut sess = CounterSession::new(fb.clone(), Duration::from_millis(20));
        sess.probe_and_save_initial().unwrap();
        sess.arm().unwrap();
        let pw = sess.start_window(CounterPair::L2Fabric).unwrap();

        fb.state.lock().unwrap().stall_on_offset =
            Some((REG_EA_SE_PERFCOUNTER0_LO, Duration::from_millis(45)));

        let err = sess.finish_window(&pw).unwrap_err();
        assert!(
            matches!(err, SessionError::Watchdog(_)),
            "expected Watchdog error, got {err:?}"
        );
        sess.disarm_and_release().unwrap();
        assert!(fb.state.lock().unwrap().gfxoff_enabled);
    }
}
