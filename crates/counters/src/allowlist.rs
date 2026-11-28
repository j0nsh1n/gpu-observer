//! Closed compile-time register allowlist for GFX12 (`GC 12.0.1`, Navi 48).
//!
//! All offsets are BAR5 byte offsets computed as:
//!   `byte_offset = (GC_SEG1_BASE_DW + rel_dword_offset) * 4`
//! where `GC_SEG1_BASE_DW = 0x0000_A000` (from IP Discovery `GC` 12.0.1 segment 1)
//! and every `rel_dword_offset` has `*_BASE_IDX == 1` in Linux
//! `drivers/gpu/drm/amd/include/asic_reg/gc/gc_12_0_0_offset.h`.

/// Access permission for an allowlisted register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Read-only in this tool (`*_LO`/`*_HI` counter data and `GRBM_GFX_INDEX`,
    /// which is switched atomically by `AMDGPU_DEBUGFS_REGS2_IOC_SET_STATE_V2`).
    ReadOnly,
    /// Readable and writable (writes still require `--i-know`).
    ReadWrite,
}

/// One allowlisted GFX12 (`GC 12.0.1`) register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisterSpec {
    pub name: &'static str,
    pub byte_offset: u32,
    pub access: Access,
    /// For `*_LO` 64-bit counter registers, the paired `*_HI` byte offset (`byte_offset + 4`).
    pub paired_hi: Option<u32>,
}

/// GC 12.0.1 segment-1 base address in dwords (`/sys/class/drm/card1/device/ip_discovery/die/0/GC/0/base_addr`).
pub const GC_SEG1_BASE_DW: u32 = 0x0000_A000;

const fn seg1_byte_off(rel_dw: u32) -> u32 {
    (GC_SEG1_BASE_DW + rel_dw) * 4
}

// Named BAR5 byte offsets used by the `serve` counter loop (all in ALLOWLIST).
pub const REG_CP_PERFMON_CNTL_1: u32 = seg1_byte_off(0x3808); // 0x36020
pub const REG_RLC_PERFMON_CNTL: u32 = seg1_byte_off(0x3cc0); // 0x37300
pub const REG_RLC_CGTT_MGCG_OVERRIDE: u32 = seg1_byte_off(0x4c48); // 0x3b120
pub const REG_EA_SE_PERFCOUNTER0_SELECT: u32 = seg1_byte_off(0x3a20); // 0x36880
pub const REG_EA_SE_PERFCOUNTER0_SELECT1: u32 = seg1_byte_off(0x3a21); // 0x36884
pub const REG_EA_SE_PERFCOUNTER1_SELECT: u32 = seg1_byte_off(0x3a22); // 0x36888
pub const REG_EA_SE_PERFCOUNTER0_LO: u32 = seg1_byte_off(0x3270); // 0x349c0
pub const REG_EA_SE_PERFCOUNTER0_HI: u32 = seg1_byte_off(0x3271); // 0x349c4
pub const REG_EA_SE_PERFCOUNTER1_LO: u32 = seg1_byte_off(0x3272); // 0x349c8
pub const REG_EA_SE_PERFCOUNTER1_HI: u32 = seg1_byte_off(0x3273); // 0x349cc

/// Closed 34-register allowlist covering GRBM index, CP/RLC perfmon control,
/// RLC perfmon clock-gating override, and `GC_EA_CPWD`, `GC_EA_SE`, and `GL2C`
/// select + counter LO/HI registers on `GC 12.0.1`.
pub const ALLOWLIST: &[RegisterSpec] = &[
    // GRBM & global perfmon control / clock-gating override
    RegisterSpec {
        name: "GRBM_GFX_INDEX",
        byte_offset: seg1_byte_off(0x2200), // 0x30800 (gc_12_0_0_offset.h:4566)
        access: Access::ReadOnly,
        paired_hi: None,
    },
    RegisterSpec {
        name: "CP_PERFMON_CNTL_1",
        byte_offset: seg1_byte_off(0x3808), // 0x36020 (gc_12_0_0_offset.h:10177)
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "RLC_PERFMON_CNTL",
        byte_offset: seg1_byte_off(0x3cc0), // 0x37300 (gc_12_0_0_offset.h:5984)
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "RLC_CGTT_MGCG_OVERRIDE",
        byte_offset: seg1_byte_off(0x4c48), // 0x3b120 (gc_12_0_0_offset.h:6398)
        access: Access::ReadWrite,
        paired_hi: None,
    },
    // GC_EA_CPWD select & counter registers (gc_12_0_0_offset.h:5652-5659, 5836-5841)
    RegisterSpec {
        name: "GC_EA_CPWD_PERFCOUNTER0_SELECT",
        byte_offset: seg1_byte_off(0x3a00), // 0x36800
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GC_EA_CPWD_PERFCOUNTER0_SELECT1",
        byte_offset: seg1_byte_off(0x3a01), // 0x36804
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GC_EA_CPWD_PERFCOUNTER1_SELECT",
        byte_offset: seg1_byte_off(0x3a02), // 0x36808
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GC_EA_CPWD_PERFCOUNTER0_LO",
        byte_offset: seg1_byte_off(0x3260), // 0x34980
        access: Access::ReadOnly,
        paired_hi: Some(seg1_byte_off(0x3261)),
    },
    RegisterSpec {
        name: "GC_EA_CPWD_PERFCOUNTER0_HI",
        byte_offset: seg1_byte_off(0x3261), // 0x34984
        access: Access::ReadOnly,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GC_EA_CPWD_PERFCOUNTER1_LO",
        byte_offset: seg1_byte_off(0x3262), // 0x34988
        access: Access::ReadOnly,
        paired_hi: Some(seg1_byte_off(0x3263)),
    },
    RegisterSpec {
        name: "GC_EA_CPWD_PERFCOUNTER1_HI",
        byte_offset: seg1_byte_off(0x3263), // 0x3498c
        access: Access::ReadOnly,
        paired_hi: None,
    },
    // GC_EA_SE select & counter registers (gc_12_0_0_offset.h:5660-5667, 5842-5847)
    RegisterSpec {
        name: "GC_EA_SE_PERFCOUNTER0_SELECT",
        byte_offset: seg1_byte_off(0x3a20), // 0x36880
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GC_EA_SE_PERFCOUNTER0_SELECT1",
        byte_offset: seg1_byte_off(0x3a21), // 0x36884
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GC_EA_SE_PERFCOUNTER1_SELECT",
        byte_offset: seg1_byte_off(0x3a22), // 0x36888
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GC_EA_SE_PERFCOUNTER0_LO",
        byte_offset: seg1_byte_off(0x3270), // 0x349c0
        access: Access::ReadOnly,
        paired_hi: Some(seg1_byte_off(0x3271)),
    },
    RegisterSpec {
        name: "GC_EA_SE_PERFCOUNTER0_HI",
        byte_offset: seg1_byte_off(0x3271), // 0x349c4
        access: Access::ReadOnly,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GC_EA_SE_PERFCOUNTER1_LO",
        byte_offset: seg1_byte_off(0x3272), // 0x349c8
        access: Access::ReadOnly,
        paired_hi: Some(seg1_byte_off(0x3273)),
    },
    RegisterSpec {
        name: "GC_EA_SE_PERFCOUNTER1_HI",
        byte_offset: seg1_byte_off(0x3273), // 0x349cc
        access: Access::ReadOnly,
        paired_hi: None,
    },
    // GL2C select & counter registers (gc_12_0_0_offset.h:5668-5683, 5848-5863)
    RegisterSpec {
        name: "GL2C_PERFCOUNTER0_SELECT",
        byte_offset: seg1_byte_off(0x3b80), // 0x36e00
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER0_SELECT1",
        byte_offset: seg1_byte_off(0x3b81), // 0x36e04
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER1_SELECT",
        byte_offset: seg1_byte_off(0x3b82), // 0x36e08
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER1_SELECT1",
        byte_offset: seg1_byte_off(0x3b83), // 0x36e0c
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER2_SELECT",
        byte_offset: seg1_byte_off(0x3b84), // 0x36e10
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER2_SELECT1",
        byte_offset: seg1_byte_off(0x3b85), // 0x36e14
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER3_SELECT",
        byte_offset: seg1_byte_off(0x3b86), // 0x36e18
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER3_SELECT1",
        byte_offset: seg1_byte_off(0x3b87), // 0x36e1c
        access: Access::ReadWrite,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER0_LO",
        byte_offset: seg1_byte_off(0x3380), // 0x34e00
        access: Access::ReadOnly,
        paired_hi: Some(seg1_byte_off(0x3381)),
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER0_HI",
        byte_offset: seg1_byte_off(0x3381), // 0x34e04
        access: Access::ReadOnly,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER1_LO",
        byte_offset: seg1_byte_off(0x3382), // 0x34e08
        access: Access::ReadOnly,
        paired_hi: Some(seg1_byte_off(0x3383)),
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER1_HI",
        byte_offset: seg1_byte_off(0x3383), // 0x34e0c
        access: Access::ReadOnly,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER2_LO",
        byte_offset: seg1_byte_off(0x3384), // 0x34e10
        access: Access::ReadOnly,
        paired_hi: Some(seg1_byte_off(0x3385)),
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER2_HI",
        byte_offset: seg1_byte_off(0x3385), // 0x34e14
        access: Access::ReadOnly,
        paired_hi: None,
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER3_LO",
        byte_offset: seg1_byte_off(0x3386), // 0x34e18
        access: Access::ReadOnly,
        paired_hi: Some(seg1_byte_off(0x3387)),
    },
    RegisterSpec {
        name: "GL2C_PERFCOUNTER3_HI",
        byte_offset: seg1_byte_off(0x3387), // 0x34e1c
        access: Access::ReadOnly,
        paired_hi: None,
    },
];

/// Look up an allowlisted register for reading.
pub fn lookup_read(byte_offset: u32) -> Result<&'static RegisterSpec, String> {
    if byte_offset & 0x3 != 0 {
        return Err(format!(
            "register byte offset 0x{byte_offset:x} is not 4-byte aligned"
        ));
    }
    ALLOWLIST
        .iter()
        .find(|r| r.byte_offset == byte_offset)
        .ok_or_else(|| {
            format!(
                "register byte offset 0x{byte_offset:x} is not in the compiled-in GFX12 allowlist"
            )
        })
}

/// Look up an allowlisted register for writing (refuses unlisted and ReadOnly offsets).
pub fn lookup_write(byte_offset: u32) -> Result<&'static RegisterSpec, String> {
    let spec = lookup_read(byte_offset)?;
    match spec.access {
        Access::ReadWrite => Ok(spec),
        Access::ReadOnly => Err(format!(
            "refusing write to read-only register {} (0x{:x})",
            spec.name, spec.byte_offset
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn allowlist_entries_are_unique_aligned_and_inside_bar5() {
        assert_eq!(ALLOWLIST.len(), 34);
        let mut seen = HashSet::new();
        for reg in ALLOWLIST {
            assert_eq!(reg.byte_offset & 0x3, 0, "{} unaligned", reg.name);
            assert!(
                reg.byte_offset < 0x80000,
                "{} outside 512 KiB BAR5",
                reg.name
            );
            assert!(
                seen.insert(reg.byte_offset),
                "duplicate offset 0x{:x}",
                reg.byte_offset
            );
            if let Some(hi) = reg.paired_hi {
                assert_eq!(hi, reg.byte_offset + 4);
                let hi_spec = lookup_read(hi).expect("paired HI must be allowlisted");
                assert_eq!(hi_spec.access, Access::ReadOnly);
            }
        }
    }

    #[test]
    fn known_offsets_match_gc_12_0_0_header() {
        assert_eq!(lookup_read(0x30800).unwrap().name, "GRBM_GFX_INDEX");
        assert_eq!(lookup_read(0x36020).unwrap().name, "CP_PERFMON_CNTL_1");
        assert_eq!(lookup_read(0x37300).unwrap().name, "RLC_PERFMON_CNTL");
        assert_eq!(lookup_read(0x3B120).unwrap().name, "RLC_CGTT_MGCG_OVERRIDE");
        assert_eq!(
            lookup_read(0x36800).unwrap().name,
            "GC_EA_CPWD_PERFCOUNTER0_SELECT"
        );
        assert_eq!(
            lookup_read(0x36804).unwrap().name,
            "GC_EA_CPWD_PERFCOUNTER0_SELECT1"
        );
        assert_eq!(
            lookup_read(0x36808).unwrap().name,
            "GC_EA_CPWD_PERFCOUNTER1_SELECT"
        );
        assert_eq!(
            lookup_read(0x34980).unwrap().name,
            "GC_EA_CPWD_PERFCOUNTER0_LO"
        );
        assert_eq!(
            lookup_read(0x3498C).unwrap().name,
            "GC_EA_CPWD_PERFCOUNTER1_HI"
        );
        assert_eq!(
            lookup_read(0x36880).unwrap().name,
            "GC_EA_SE_PERFCOUNTER0_SELECT"
        );
        assert_eq!(
            lookup_read(0x36884).unwrap().name,
            "GC_EA_SE_PERFCOUNTER0_SELECT1"
        );
        assert_eq!(
            lookup_read(0x36888).unwrap().name,
            "GC_EA_SE_PERFCOUNTER1_SELECT"
        );
        assert_eq!(
            lookup_read(0x349C0).unwrap().name,
            "GC_EA_SE_PERFCOUNTER0_LO"
        );
        assert_eq!(
            lookup_read(0x349CC).unwrap().name,
            "GC_EA_SE_PERFCOUNTER1_HI"
        );
        assert_eq!(
            lookup_read(0x36E00).unwrap().name,
            "GL2C_PERFCOUNTER0_SELECT"
        );
        assert_eq!(
            lookup_read(0x36E1C).unwrap().name,
            "GL2C_PERFCOUNTER3_SELECT1"
        );
        assert_eq!(lookup_read(0x34E00).unwrap().name, "GL2C_PERFCOUNTER0_LO");
        assert_eq!(lookup_read(0x34E1C).unwrap().name, "GL2C_PERFCOUNTER3_HI");
    }

    #[test]
    fn unlisted_and_unaligned_offsets_are_refused() {
        for bad in [
            0x00000,    // MMIO start
            0x08010,    // GRBM_STATUS (not in counter allowlist)
            0x36021,    // unaligned
            0x3680C,    // non-existent GC_EA_CPWD_PERFCOUNTER1_SELECT1
            0x3688C,    // non-existent GC_EA_SE_PERFCOUNTER1_SELECT1
            0x1A380200, // SMN PCIE_PERF_COUNT_CNTL (SMU-owned, refused)
            0xFFFF_FFFC,
        ] {
            assert!(
                lookup_read(bad).is_err(),
                "0x{bad:x} should be refused for read"
            );
            assert!(
                lookup_write(bad).is_err(),
                "0x{bad:x} should be refused for write"
            );
        }
    }

    #[test]
    fn write_refuses_readonly_registers_and_allows_select_and_cntl() {
        assert!(lookup_write(0x30800).is_err()); // GRBM_GFX_INDEX
        assert!(lookup_write(0x34980).is_err()); // GC_EA_CPWD_PERFCOUNTER0_LO
        assert!(lookup_write(0x349C4).is_err()); // GC_EA_SE_PERFCOUNTER0_HI
        assert!(lookup_write(0x34E00).is_err()); // GL2C_PERFCOUNTER0_LO

        assert!(lookup_write(0x36020).is_ok()); // CP_PERFMON_CNTL_1
        assert!(lookup_write(0x37300).is_ok()); // RLC_PERFMON_CNTL
        assert!(lookup_write(0x3B120).is_ok()); // RLC_CGTT_MGCG_OVERRIDE
        assert!(lookup_write(0x36800).is_ok()); // GC_EA_CPWD_PERFCOUNTER0_SELECT
        assert!(lookup_write(0x36804).is_ok()); // GC_EA_CPWD_PERFCOUNTER0_SELECT1
        assert!(lookup_write(0x36880).is_ok()); // GC_EA_SE_PERFCOUNTER0_SELECT
        assert!(lookup_write(0x36E00).is_ok()); // GL2C_PERFCOUNTER0_SELECT
    }
}
