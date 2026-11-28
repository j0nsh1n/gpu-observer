//! Kernel ABI layout for `AMDGPU_DEBUGFS_REGS2_IOC_SET_STATE_V2`.
//!
//! Exact source citations (Linux `torvalds/linux` master):
//! - `drivers/gpu/drm/amd/amdgpu/amdgpu_umr.h:38-47`: `struct amdgpu_debugfs_regs2_iocdata_v2`
//! - `drivers/gpu/drm/amd/amdgpu/amdgpu_umr.h:71-74`: `enum AMDGPU_DEBUGFS_REGS2_CMDS`
//! - `drivers/gpu/drm/amd/amdgpu/amdgpu_umr.h:82`: `AMDGPU_DEBUGFS_REGS2_IOC_SET_STATE_V2`
//! - `drivers/gpu/drm/amd/amdgpu/amdgpu_debugfs.c:280-325,348-353`: validation,
//!   `amdgpu_gfx_select_se_sh`, and automatic broadcast restore after each op.

use std::mem::{align_of, offset_of, size_of};

/// Sentinel passed in `grbm.{se, sh, instance}` to broadcast writes (`0xFFFFFFFF`).
/// `gfx_v12_0.c:1702-1717` maps `0xffffffff` to `*_BROADCAST_WRITES = 1`.
pub const GRBM_BROADCAST: u32 = 0xFFFF_FFFF;

/// Linux generic `_IOWR(type, nr, size)`:
/// `(3 << 30) | (size << 16) | (type << 8) | nr`.
const fn linux_iowr(ty: u32, nr: u32, size: u32) -> u32 {
    (3u32 << 30) | (size << 16) | (ty << 8) | nr
}

/// `AMDGPU_DEBUGFS_REGS2_IOC_SET_STATE_V2`:
/// `_IOWR(0x20, 1, struct amdgpu_debugfs_regs2_iocdata_v2)` = `0xC02C_2001`.
pub const AMDGPU_DEBUGFS_REGS2_IOC_SET_STATE_V2: u32 =
    linux_iowr(0x20, 1, size_of::<Regs2IocDataV2>() as u32);

/// GRBM SE/SH/instance selector nested inside `amdgpu_debugfs_regs2_iocdata_v2`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrbmBank {
    pub se: u32,
    pub sh: u32,
    pub instance: u32,
}

impl Default for GrbmBank {
    fn default() -> Self {
        Self {
            se: GRBM_BROADCAST,
            sh: GRBM_BROADCAST,
            instance: GRBM_BROADCAST,
        }
    }
}

/// SRBM ME/pipe/queue/vmid selector nested inside `amdgpu_debugfs_regs2_iocdata_v2`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SrbmBank {
    pub me: u32,
    pub pipe: u32,
    pub queue: u32,
    pub vmid: u32,
}

/// Exact ABI mirror of `struct amdgpu_debugfs_regs2_iocdata_v2` (`amdgpu_umr.h:38-47`).
/// Note field order: `use_srbm` is at offset 0, `use_grbm` is at offset 4.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Regs2IocDataV2 {
    pub use_srbm: u32,
    pub use_grbm: u32,
    pub pg_lock: u32,
    pub grbm: GrbmBank,
    pub srbm: SrbmBank,
    pub xcc_id: u32,
}

impl Regs2IocDataV2 {
    /// Global register access (no GRBM bank switch, `pg_lock = 1`).
    pub fn global() -> Self {
        Self {
            use_srbm: 0,
            use_grbm: 0,
            pg_lock: 1,
            grbm: GrbmBank::default(),
            srbm: SrbmBank::default(),
            xcc_id: 0,
        }
    }

    /// GRBM-banked register access (`use_grbm = 1`, `pg_lock = 1`).
    /// Pass `GRBM_BROADCAST` (`0xFFFFFFFF`) for any broadcast axis.
    pub fn with_grbm(se: u32, sh: u32, instance: u32) -> Self {
        Self {
            use_srbm: 0,
            use_grbm: 1,
            pg_lock: 1,
            grbm: GrbmBank { se, sh, instance },
            srbm: SrbmBank::default(),
            xcc_id: 0,
        }
    }
}

// Compile-time ABI assertions against Linux `amdgpu_umr.h:38-47,82`.
const _: () = assert!(size_of::<GrbmBank>() == 12);
const _: () = assert!(size_of::<SrbmBank>() == 16);
const _: () = assert!(size_of::<Regs2IocDataV2>() == 44);
const _: () = assert!(align_of::<Regs2IocDataV2>() == 4);
const _: () = assert!(offset_of!(Regs2IocDataV2, use_srbm) == 0);
const _: () = assert!(offset_of!(Regs2IocDataV2, use_grbm) == 4);
const _: () = assert!(offset_of!(Regs2IocDataV2, pg_lock) == 8);
const _: () = assert!(offset_of!(Regs2IocDataV2, grbm) == 12);
const _: () = assert!(offset_of!(Regs2IocDataV2, grbm.se) == 12);
const _: () = assert!(offset_of!(Regs2IocDataV2, grbm.sh) == 16);
const _: () = assert!(offset_of!(Regs2IocDataV2, grbm.instance) == 20);
const _: () = assert!(offset_of!(Regs2IocDataV2, srbm) == 24);
const _: () = assert!(offset_of!(Regs2IocDataV2, srbm.me) == 24);
const _: () = assert!(offset_of!(Regs2IocDataV2, srbm.pipe) == 28);
const _: () = assert!(offset_of!(Regs2IocDataV2, srbm.queue) == 32);
const _: () = assert!(offset_of!(Regs2IocDataV2, srbm.vmid) == 36);
const _: () = assert!(offset_of!(Regs2IocDataV2, xcc_id) == 40);
const _: () = assert!(AMDGPU_DEBUGFS_REGS2_IOC_SET_STATE_V2 == 0xC02C_2001);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_v2_struct_layout_and_number_match_linux_kernel() {
        assert_eq!(size_of::<Regs2IocDataV2>(), 44);
        assert_eq!(align_of::<Regs2IocDataV2>(), 4);
        assert_eq!(offset_of!(Regs2IocDataV2, use_srbm), 0);
        assert_eq!(offset_of!(Regs2IocDataV2, use_grbm), 4);
        assert_eq!(offset_of!(Regs2IocDataV2, pg_lock), 8);
        assert_eq!(offset_of!(Regs2IocDataV2, grbm), 12);
        assert_eq!(offset_of!(Regs2IocDataV2, srbm), 24);
        assert_eq!(offset_of!(Regs2IocDataV2, xcc_id), 40);
        assert_eq!(AMDGPU_DEBUGFS_REGS2_IOC_SET_STATE_V2, 0xC02C_2001);
    }

    #[test]
    fn constructors_set_expected_flags() {
        let g = Regs2IocDataV2::global();
        assert_eq!(g.use_srbm, 0);
        assert_eq!(g.use_grbm, 0);
        assert_eq!(g.pg_lock, 1);
        assert_eq!(g.xcc_id, 0);

        let b = Regs2IocDataV2::with_grbm(2, GRBM_BROADCAST, 15);
        assert_eq!(b.use_srbm, 0);
        assert_eq!(b.use_grbm, 1);
        assert_eq!(b.pg_lock, 1);
        assert_eq!(b.grbm.se, 2);
        assert_eq!(b.grbm.sh, GRBM_BROADCAST);
        assert_eq!(b.grbm.instance, 15);
        assert_eq!(b.xcc_id, 0);
    }
}
