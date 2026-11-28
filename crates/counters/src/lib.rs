//! Root-only GFX12 (`GC 12.0.1`, Navi 48) per-instance hardware performance
//! counter register tool and Unix-socket service (`gpu-counters serve`) using
//! Linux `amdgpu` debugfs (`amdgpu_regs2` with
//! `AMDGPU_DEBUGFS_REGS2_IOC_SET_STATE_V2`, and `amdgpu_gfxoff`).
//!
//! Every register offset is checked against a closed, compile-time allowlist
//! derived from `drivers/gpu/drm/amd/include/asic_reg/gc/gc_12_0_0_offset.h`
//! and the Navi 48 (`GC 12.0.1`) segment-1 base (`0x0000A000` dwords).

pub mod allowlist;
pub mod backend;
pub mod cli;
pub mod debugfs;
pub mod ioctl;
pub mod preflight;
pub mod protocol;
pub mod serve;
pub mod watch;
