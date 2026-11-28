//! Isolated read-only GFX12 (GC 12.x) status register reader.
//!
//! This is the sole module allowed to open a GPU render node. It opens only
//! `/dev/dri/renderD*` with `O_RDONLY | O_CLOEXEC | O_NONBLOCK`, validates
//! `ip_discovery` GC major version 12 before opening, and issues only
//! `DRM_IOCTL_AMDGPU_INFO` with query `AMDGPU_INFO_READ_MMR_REG` (`0x15`)
//! across a closed 9-register GFX12 allowlist, or `AMDGPU_INFO_DEV_INFO`
//! (`0x16`) for read-only chip layout while the render node is already open.
//!
//! Kernel header citations (Linux `torvalds/linux` master & local headers):
//! - `/usr/include/drm/drm.h:1070-1073,1357`: `DRM_IOCTL_BASE = 'd'`,
//!   `DRM_COMMAND_BASE = 0x40`, `DRM_IOW(nr, type)`.
//! - `/usr/include/drm/amdgpu_drm.h:46,68,1185-1187,1265-1268,1300-1332,1433-1542`:
//!   `DRM_IOCTL_AMDGPU_INFO`, `AMDGPU_INFO_READ_MMR_REG = 0x15`,
//!   `AMDGPU_INFO_DEV_INFO = 0x16`, `struct drm_amdgpu_info` (32 bytes),
//!   `struct drm_amdgpu_info_device` (440 bytes), broadcast SE/SH mask `0x0000_ffff`.
//! - `drivers/gpu/drm/amd/amdgpu/soc24.c:114-134,161-162`:
//!   `soc24_allowed_read_registers[]` and `reg_offset[hwip][inst][seg] + offset`.
//! - `drivers/gpu/drm/amd/amdgpu/amdgpu_kms.c:889-949`:
//!   contiguous multi-dword `AMDGPU_INFO_READ_MMR_REG` handling.
//! - `drivers/gpu/drm/amd/include/asic_reg/gc/gc_12_0_0_offset.h` and
//!   `gc_12_0_0_sh_mask.h`: relative offsets and unit busy bit masks.

use std::ffi::CString;
use std::fs;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// `DRM_IOW(DRM_COMMAND_BASE + 0x05, struct drm_amdgpu_info)` on Linux:
/// `_IOC_WRITE (1 << 30) | (32 << 16) | ('d' << 8) | 0x45`.
const DRM_IOCTL_AMDGPU_INFO: libc::Ioctl = 0x4020_6445;

/// Query id in `/usr/include/drm/amdgpu_drm.h:1185`.
const AMDGPU_INFO_READ_MMR_REG: u32 = 0x15;

/// Query id in `/usr/include/drm/amdgpu_drm.h:1187`.
const AMDGPU_INFO_DEV_INFO: u32 = 0x16;

/// Broadcast instance across all Shader Engines (`0xff << 0`) and Shader
/// Arrays (`0xff << 8`); `amdgpu_kms.c:903-909` translates this to `0xffffffff`.
const MMR_BROADCAST_INSTANCE: u32 = 0x0000_ffff;

/// `struct drm_amdgpu_info` `read_mmr_reg` union branch (`amdgpu_drm.h:1325-1332`).
#[repr(C)]
struct ReadMmrRegPayload {
    dword_offset: u32,
    count: u32,
    instance: u32,
    flags: u32,
}

/// `struct drm_amdgpu_info` (`amdgpu_drm.h:1300-1347`), exact 32-byte layout.
#[repr(C)]
struct DrmAmdgpuInfo {
    return_pointer: u64,
    return_size: u32,
    query: u32,
    read_mmr_reg: ReadMmrRegPayload,
}

const _: () = assert!(size_of::<DrmAmdgpuInfo>() == 32);

/// `struct drm_amdgpu_info_device` (`/usr/include/drm/amdgpu_drm.h:1433-1542`),
/// exact 440-byte kernel ABI layout.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrmAmdgpuInfoDevice {
    pub device_id: u32,
    pub chip_rev: u32,
    pub external_rev: u32,
    pub pci_rev: u32,
    pub family: u32,
    pub num_shader_engines: u32,
    pub num_shader_arrays_per_engine: u32,
    pub gpu_counter_freq: u32,
    pub max_engine_clock: u64,
    pub max_memory_clock: u64,
    pub cu_active_number: u32,
    pub cu_ao_mask: u32,
    pub cu_bitmap: [[u32; 4]; 4],
    pub enabled_rb_pipes_mask: u32,
    pub num_rb_pipes: u32,
    pub num_hw_gfx_contexts: u32,
    pub pcie_gen: u32,
    pub ids_flags: u64,
    pub virtual_address_offset: u64,
    pub virtual_address_max: u64,
    pub virtual_address_alignment: u32,
    pub pte_fragment_size: u32,
    pub gart_page_size: u32,
    pub ce_ram_size: u32,
    pub vram_type: u32,
    pub vram_bit_width: u32,
    pub vce_harvest_config: u32,
    pub gc_double_offchip_lds_buf: u32,
    pub prim_buf_gpu_addr: u64,
    pub pos_buf_gpu_addr: u64,
    pub cntl_sb_buf_gpu_addr: u64,
    pub param_buf_gpu_addr: u64,
    pub prim_buf_size: u32,
    pub pos_buf_size: u32,
    pub cntl_sb_buf_size: u32,
    pub param_buf_size: u32,
    pub wave_front_size: u32,
    pub num_shader_visible_vgprs: u32,
    pub num_cu_per_sh: u32,
    pub num_tcc_blocks: u32,
    pub gs_vgt_table_depth: u32,
    pub gs_prim_buffer_depth: u32,
    pub max_gs_waves_per_vgt: u32,
    pub pcie_num_lanes: u32,
    pub cu_ao_bitmap: [[u32; 4]; 4],
    pub high_va_offset: u64,
    pub high_va_max: u64,
    pub pa_sc_tile_steering_override: u32,
    pub pad: u32,
    pub tcc_disabled_mask: u64,
    pub min_engine_clock: u64,
    pub min_memory_clock: u64,
    pub tcp_cache_size: u32,
    pub num_sqc_per_wgp: u32,
    pub sqc_data_cache_size: u32,
    pub sqc_inst_cache_size: u32,
    pub gl1c_cache_size: u32,
    pub gl2c_cache_size: u32,
    pub mall_size: u64,
    pub enabled_rb_pipes_mask_hi: u32,
    pub shadow_size: u32,
    pub shadow_alignment: u32,
    pub csa_size: u32,
    pub csa_alignment: u32,
    pub userq_ip_mask: u32,
}

const _: () = assert!(size_of::<DrmAmdgpuInfoDevice>() == 440);
const _: () = assert!(offset_of!(DrmAmdgpuInfoDevice, num_shader_engines) == 20);
const _: () = assert!(offset_of!(DrmAmdgpuInfoDevice, num_shader_arrays_per_engine) == 24);
const _: () = assert!(offset_of!(DrmAmdgpuInfoDevice, cu_active_number) == 48);
const _: () = assert!(offset_of!(DrmAmdgpuInfoDevice, num_rb_pipes) == 124);
const _: () = assert!(offset_of!(DrmAmdgpuInfoDevice, gl2c_cache_size) == 404);
const _: () = assert!(offset_of!(DrmAmdgpuInfoDevice, mall_size) == 408);

/// Read-only chip topology reported by `AMDGPU_INFO_DEV_INFO`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChipLayout {
    pub num_shader_engines: u32,
    pub num_shader_arrays_per_engine: u32,
    pub cu_active_number: u32,
    pub num_rb_pipes: u32,
    pub gl2c_cache_size: u32,
    pub mall_size: u64,
}

/// Extracts chip layout fields from a raw `drm_amdgpu_info_device` struct.
pub fn decode_dev_info(raw: &DrmAmdgpuInfoDevice) -> ChipLayout {
    ChipLayout {
        num_shader_engines: raw.num_shader_engines,
        num_shader_arrays_per_engine: raw.num_shader_arrays_per_engine,
        cu_active_number: raw.cu_active_number,
        num_rb_pipes: raw.num_rb_pipes,
        gl2c_cache_size: raw.gl2c_cache_size,
        mall_size: raw.mall_size,
    }
}

/// Hardware IP block whose segment-0 base address shifts a register offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IpBlock {
    Gc,
    Sdma0,
    Sdma1,
}

/// One contiguous ioctl batch inside the closed 9-register GFX12 allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AllowlistedBatch {
    block: IpBlock,
    rel_dword_offset: u32,
    count: u32,
    slot_start: usize,
}

/// Closed allowlist of 9 GFX12 status registers batched into 6 contiguous reads.
/// Every MMR ioctl in this module indexes directly into this table.
const GFX12_ALLOWLIST: [AllowlistedBatch; 6] = [
    // 0: regGRBM_STATUS2 (soc24.c:116, gc_12_0_0_offset.h:1998)
    AllowlistedBatch {
        block: IpBlock::Gc,
        rel_dword_offset: 0x0da2,
        count: 1,
        slot_start: 0,
    },
    // 1..=3: regGRBM_STATUS, regGRBM_STATUS_SE0, regGRBM_STATUS_SE1
    // (soc24.c:115,117,118; gc_12_0_0_offset.h:2002,2004,2006)
    AllowlistedBatch {
        block: IpBlock::Gc,
        rel_dword_offset: 0x0da4,
        count: 3,
        slot_start: 1,
    },
    // 4..=5: regGRBM_STATUS_SE2, regGRBM_STATUS_SE3
    // (soc24.c:119,120; gc_12_0_0_offset.h:2016,2018)
    AllowlistedBatch {
        block: IpBlock::Gc,
        rel_dword_offset: 0x0dae,
        count: 2,
        slot_start: 4,
    },
    // 6: regCP_CPC_BUSY_STAT (soc24.c:130, gc_12_0_0_offset.h:2092)
    AllowlistedBatch {
        block: IpBlock::Gc,
        rel_dword_offset: 0x0e25,
        count: 1,
        slot_start: 6,
    },
    // 7: regSDMA0_STATUS_REG (soc24.c:121, gc_12_0_0_offset.h:56)
    AllowlistedBatch {
        block: IpBlock::Sdma0,
        rel_dword_offset: 0x0024,
        count: 1,
        slot_start: 7,
    },
    // 8: regSDMA1_STATUS_REG (soc24.c:122, gc_12_0_0_offset.h:1038)
    AllowlistedBatch {
        block: IpBlock::Sdma1,
        rel_dword_offset: 0x0624,
        count: 1,
        slot_start: 8,
    },
];

// GRBM_STATUS bit masks (gc_12_0_0_sh_mask.h:5918-5952)
const GRBM_GUI_ACTIVE: u32 = 1 << 31;
const GRBM_CB_BUSY: u32 = 1 << 30;
const GRBM_CP_COHERENCY_BUSY: u32 = 1 << 28;
const GRBM_DB_BUSY: u32 = 1 << 26;
const GRBM_PA_BUSY: u32 = 1 << 25;
const GRBM_SC_BUSY: u32 = 1 << 24;
const GRBM_BCI_BUSY: u32 = 1 << 23;
const GRBM_SPI_BUSY: u32 = 1 << 22;
const GRBM_GE_BUSY: u32 = 1 << 21;
const GRBM_SX_BUSY: u32 = 1 << 20;
const GRBM_TA_BUSY: u32 = 1 << 14;

// GRBM_STATUS2 bit masks (gc_12_0_0_sh_mask.h:5865-5896)
const GRBM2_CPG_BUSY: u32 = 1 << 30;
const GRBM2_CPC_BUSY: u32 = 1 << 29;
const GRBM2_CPF_BUSY: u32 = 1 << 28;
const GRBM2_TCP_BUSY: u32 = 1 << 27;
const GRBM2_RLC_BUSY: u32 = 1 << 26;
const GRBM2_SDMA_BUSY: u32 = 1 << 21;
const GRBM2_EA_LINK_BUSY: u32 = 1 << 20;
const GRBM2_EA_BUSY: u32 = 1 << 16;
const GRBM2_UTCL2_BUSY: u32 = 1 << 15;

// CP_CPC_BUSY_STAT masks (gc_12_0_0_sh_mask.h:6460-6463, 6473-6476)
const CPC_MEC1_PIPES_MASK: u32 = 0x0000_3c00;
const CPC_MEC2_PIPES_MASK: u32 = 0x3c00_0000;

// SDMA{0,1}_STATUS_REG inverted idle bit (gc_12_0_0_sh_mask.h:142,169)
const SDMA_IDLE_BIT: u32 = 1 << 0;

// GRBM_STATUS_SE0..3 bit masks (gc_12_0_0_sh_mask.h:5954-6018, 6074-6138)
const SE_CB_BUSY: u32 = 1 << 31;
const SE_DB_BUSY: u32 = 1 << 30;
const SE_SC_BUSY: u32 = 1 << 29;
const SE_SPI_BUSY: u32 = 1 << 27;
const SE_SX_BUSY: u32 = 1 << 26;
const SE_TA_BUSY: u32 = 1 << 25;
const SE_PA_BUSY: u32 = 1 << 24;
const SE_BCI_BUSY: u32 = 1 << 22;
const SE_PC_BUSY: u32 = 1 << 7;
const SE_GL1XCC_BUSY: u32 = 1 << 6;
const SE_GL1CC_BUSY: u32 = 1 << 5;
const SE_TCP_BUSY: u32 = 1 << 4;
const SE_UTCL1_BUSY: u32 = 1 << 3;

/// Validated `ip_discovery` and render-node discovery info for one GFX12 card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gfx12Target {
    pub gc_version: String,
    pub gc_base: u32,
    pub sdma0_base: Option<u32>,
    pub sdma1_base: Option<u32>,
    /// Safe basename such as `renderD128` (never a path with slashes).
    pub render_node: String,
}

/// Outcome of inspecting a card's sysfs `ip_discovery` without opening any device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryResult {
    Supported(Gfx12Target),
    Unsupported {
        gc_version: Option<String>,
        reason: String,
    },
}

/// Validates a render-node filename from `<device>/drm/` (`renderD` + digits).
pub fn is_valid_render_node_name(name: &str) -> bool {
    let Some(digits) = name.strip_prefix("renderD") else {
        return false;
    };
    !digits.is_empty() && digits.len() <= 5 && digits.bytes().all(|b| b.is_ascii_digit())
}

fn read_u32_decimal(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_seg0_base(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    let line = text.lines().next()?.trim();
    let hex = line
        .strip_prefix("0x")
        .or_else(|| line.strip_prefix("0X"))
        .unwrap_or(line);
    u32::from_str_radix(hex, 16).ok()
}

fn find_render_node(device_dir: &Path) -> Option<String> {
    let entries = fs::read_dir(device_dir.join("drm")).ok()?;
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| is_valid_render_node_name(name))
        .collect();
    names.sort();
    names.into_iter().next()
}

/// Inspects `<card_device_dir>/ip_discovery` and `<card_device_dir>/drm`
/// purely via sysfs files (never opens any device node).
pub fn discover_gfx12(device_dir: &Path) -> DiscoveryResult {
    let gc_dir = device_dir.join("ip_discovery/die/0/GC/0");
    let (Some(major), Some(minor), Some(rev)) = (
        read_u32_decimal(&gc_dir.join("major")),
        read_u32_decimal(&gc_dir.join("minor")),
        read_u32_decimal(&gc_dir.join("revision")),
    ) else {
        return DiscoveryResult::Unsupported {
            gc_version: None,
            reason: "ip_discovery GC version not available".to_string(),
        };
    };
    let gc_version = format!("{major}.{minor}.{rev}");
    if major != 12 {
        return DiscoveryResult::Unsupported {
            gc_version: Some(gc_version.clone()),
            reason: format!("GFX12 (GC 12.x) only; this card is GC {gc_version}"),
        };
    }
    let Some(gc_base) = read_seg0_base(&gc_dir.join("base_addr")) else {
        return DiscoveryResult::Unsupported {
            gc_version: Some(gc_version),
            reason: "ip_discovery GC base address missing or invalid".to_string(),
        };
    };
    let sdma0_base = read_seg0_base(&device_dir.join("ip_discovery/die/0/SDMA0/0/base_addr"));
    let sdma1_base = read_seg0_base(&device_dir.join("ip_discovery/die/0/SDMA1/0/base_addr"));
    let Some(render_node) = find_render_node(device_dir) else {
        return DiscoveryResult::Unsupported {
            gc_version: Some(gc_version),
            reason: "render node not found under device/drm".to_string(),
        };
    };
    DiscoveryResult::Supported(Gfx12Target {
        gc_version,
        gc_base,
        sdma0_base,
        sdma1_base,
        render_node,
    })
}

/// One raw snapshot of the 9 allowlisted GFX12 status registers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RawGfx12Sample {
    pub grbm_status: u32,
    pub grbm_status2: u32,
    pub grbm_status_se: [u32; 4],
    pub cp_cpc_busy_stat: u32,
    pub sdma0_status: Option<u32>,
    pub sdma1_status: Option<u32>,
}

/// Decoded single-sample busy booleans for all 24 top-level MMR units.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodedUnits {
    pub gui: bool,
    pub cpg: bool,
    pub cpc: bool,
    pub mec1: bool,
    pub mec2: bool,
    pub cpf: bool,
    pub cp_coh: bool,
    pub rlc: bool,
    pub spi: bool,
    pub sx: bool,
    pub ge: bool,
    pub pa: bool,
    pub sc: bool,
    pub bci: bool,
    pub db: bool,
    pub cb: bool,
    pub ta: bool,
    pub tcp: bool,
    pub ea: bool,
    pub ea_link: bool,
    pub utcl2: bool,
    pub sdma: bool,
    pub sdma0: bool,
    pub sdma1: bool,
}

/// Decoded single-sample busy booleans for one Shader Engine (`SE0..SE3`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodedSe {
    pub cb: bool,
    pub db: bool,
    pub sc: bool,
    pub spi: bool,
    pub sx: bool,
    pub ta: bool,
    pub pa: bool,
    pub bci: bool,
    pub pc: bool,
    pub gl1xcc: bool,
    pub gl1cc: bool,
    pub tcp: bool,
    pub utcl1: bool,
}

/// Decoded single-sample unit activity across the chip and all four SEs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodedSample {
    pub units: DecodedUnits,
    pub se: [DecodedSe; 4],
}

/// Decodes one raw `GRBM_STATUS_SE*` register word.
pub fn decode_se(word: u32) -> DecodedSe {
    DecodedSe {
        cb: (word & SE_CB_BUSY) != 0,
        db: (word & SE_DB_BUSY) != 0,
        sc: (word & SE_SC_BUSY) != 0,
        spi: (word & SE_SPI_BUSY) != 0,
        sx: (word & SE_SX_BUSY) != 0,
        ta: (word & SE_TA_BUSY) != 0,
        pa: (word & SE_PA_BUSY) != 0,
        bci: (word & SE_BCI_BUSY) != 0,
        pc: (word & SE_PC_BUSY) != 0,
        gl1xcc: (word & SE_GL1XCC_BUSY) != 0,
        gl1cc: (word & SE_GL1CC_BUSY) != 0,
        tcp: (word & SE_TCP_BUSY) != 0,
        utcl1: (word & SE_UTCL1_BUSY) != 0,
    }
}

/// Pure decoder for one raw GFX12 status register sample.
pub fn decode_sample(raw: &RawGfx12Sample) -> DecodedSample {
    let g1 = raw.grbm_status;
    let g2 = raw.grbm_status2;
    let cpc = raw.cp_cpc_busy_stat;
    // SDMA*_STATUS_REG bit 0 is IDLE (1 = idle, 0 = busy).
    let sdma0 = raw.sdma0_status.is_some_and(|w| (w & SDMA_IDLE_BIT) == 0);
    let sdma1 = raw.sdma1_status.is_some_and(|w| (w & SDMA_IDLE_BIT) == 0);
    DecodedSample {
        units: DecodedUnits {
            gui: (g1 & GRBM_GUI_ACTIVE) != 0,
            cpg: (g2 & GRBM2_CPG_BUSY) != 0,
            cpc: (g2 & GRBM2_CPC_BUSY) != 0,
            mec1: (cpc & CPC_MEC1_PIPES_MASK) != 0,
            mec2: (cpc & CPC_MEC2_PIPES_MASK) != 0,
            cpf: (g2 & GRBM2_CPF_BUSY) != 0,
            cp_coh: (g1 & GRBM_CP_COHERENCY_BUSY) != 0,
            rlc: (g2 & GRBM2_RLC_BUSY) != 0,
            spi: (g1 & GRBM_SPI_BUSY) != 0,
            sx: (g1 & GRBM_SX_BUSY) != 0,
            ge: (g1 & GRBM_GE_BUSY) != 0,
            pa: (g1 & GRBM_PA_BUSY) != 0,
            sc: (g1 & GRBM_SC_BUSY) != 0,
            bci: (g1 & GRBM_BCI_BUSY) != 0,
            db: (g1 & GRBM_DB_BUSY) != 0,
            cb: (g1 & GRBM_CB_BUSY) != 0,
            ta: (g1 & GRBM_TA_BUSY) != 0,
            tcp: (g2 & GRBM2_TCP_BUSY) != 0,
            ea: (g2 & GRBM2_EA_BUSY) != 0,
            ea_link: (g2 & GRBM2_EA_LINK_BUSY) != 0,
            utcl2: (g2 & GRBM2_UTCL2_BUSY) != 0,
            sdma: (g2 & GRBM2_SDMA_BUSY) != 0,
            sdma0,
            sdma1,
        },
        se: [
            decode_se(raw.grbm_status_se[0]),
            decode_se(raw.grbm_status_se[1]),
            decode_se(raw.grbm_status_se[2]),
            decode_se(raw.grbm_status_se[3]),
        ],
    }
}

/// Aggregated busy percentages (`0.0..=100.0`) over one 100 ms window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct UnitPercentages {
    pub gui: f64,
    pub cpg: f64,
    pub cpc: f64,
    pub mec1: f64,
    pub mec2: f64,
    pub cpf: f64,
    pub cp_coh: f64,
    pub rlc: f64,
    pub spi: f64,
    pub sx: f64,
    pub ge: f64,
    pub pa: f64,
    pub sc: f64,
    pub bci: f64,
    pub db: f64,
    pub cb: f64,
    pub ta: f64,
    pub tcp: f64,
    pub ea: f64,
    pub ea_link: f64,
    pub utcl2: f64,
    pub sdma: f64,
    pub sdma0: f64,
    pub sdma1: f64,
}

/// Aggregated per-Shader-Engine busy percentages (`0.0..=100.0`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct SePercentages {
    pub index: u8,
    pub cb: f64,
    pub db: f64,
    pub sc: f64,
    pub spi: f64,
    pub sx: f64,
    pub ta: f64,
    pub pa: f64,
    pub bci: f64,
    pub pc: f64,
    pub gl1xcc: f64,
    pub gl1cc: f64,
    pub tcp: f64,
    pub utcl1: f64,
}

/// Accumulates inner MMR samples inside one 100 ms observer window.
#[derive(Debug, Clone, Default)]
pub struct WindowAccumulator {
    samples: u32,
    units: [u32; 24],
    se: [[u32; 13]; 4],
}

impl WindowAccumulator {
    pub fn push(&mut self, raw: &RawGfx12Sample) {
        let d = decode_sample(raw);
        let u = d.units;
        let bits = [
            u.gui, u.cpg, u.cpc, u.mec1, u.mec2, u.cpf, u.cp_coh, u.rlc, u.spi, u.sx, u.ge, u.pa,
            u.sc, u.bci, u.db, u.cb, u.ta, u.tcp, u.ea, u.ea_link, u.utcl2, u.sdma, u.sdma0,
            u.sdma1,
        ];
        for (slot, active) in self.units.iter_mut().zip(bits) {
            *slot += u32::from(active);
        }
        for (se_counts, s) in self.se.iter_mut().zip(d.se) {
            let se_bits = [
                s.cb, s.db, s.sc, s.spi, s.sx, s.ta, s.pa, s.bci, s.pc, s.gl1xcc, s.gl1cc, s.tcp,
                s.utcl1,
            ];
            for (slot, active) in se_counts.iter_mut().zip(se_bits) {
                *slot += u32::from(active);
            }
        }
        self.samples += 1;
    }

    pub fn samples(&self) -> u32 {
        self.samples
    }

    pub fn finish(&self) -> Option<(UnitPercentages, [SePercentages; 4])> {
        if self.samples == 0 {
            return None;
        }
        let denom = f64::from(self.samples);
        let pct = |hits: u32| (f64::from(hits) * 100.0 / denom * 10.0).round() / 10.0;
        let u = &self.units;
        let units = UnitPercentages {
            gui: pct(u[0]),
            cpg: pct(u[1]),
            cpc: pct(u[2]),
            mec1: pct(u[3]),
            mec2: pct(u[4]),
            cpf: pct(u[5]),
            cp_coh: pct(u[6]),
            rlc: pct(u[7]),
            spi: pct(u[8]),
            sx: pct(u[9]),
            ge: pct(u[10]),
            pa: pct(u[11]),
            sc: pct(u[12]),
            bci: pct(u[13]),
            db: pct(u[14]),
            cb: pct(u[15]),
            ta: pct(u[16]),
            tcp: pct(u[17]),
            ea: pct(u[18]),
            ea_link: pct(u[19]),
            utcl2: pct(u[20]),
            sdma: pct(u[21]),
            sdma0: pct(u[22]),
            sdma1: pct(u[23]),
        };
        let se = std::array::from_fn(|idx| {
            let c = &self.se[idx];
            SePercentages {
                index: idx as u8,
                cb: pct(c[0]),
                db: pct(c[1]),
                sc: pct(c[2]),
                spi: pct(c[3]),
                sx: pct(c[4]),
                ta: pct(c[5]),
                pa: pct(c[6]),
                bci: pct(c[7]),
                pc: pct(c[8]),
                gl1xcc: pct(c[9]),
                gl1cc: pct(c[10]),
                tcp: pct(c[11]),
                utcl1: pct(c[12]),
            }
        });
        Some((units, se))
    }
}

/// Error opening or polling the render node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MmrError {
    pub raw_os_error: Option<i32>,
    pub message: String,
    /// Safe message without local device paths (for non-loopback viewers).
    pub public_message: String,
}

impl MmrError {
    fn from_open_io(render_node: &str, err: io::Error) -> Self {
        let code = err.raw_os_error();
        let (detail, public) = if code == Some(libc::EACCES) || code == Some(libc::EPERM) {
            (
                format!("permission denied opening /dev/dri/{render_node}"),
                "permission denied opening GPU render node".to_string(),
            )
        } else {
            (
                format!("could not open /dev/dri/{render_node}: {err}"),
                "could not open GPU render node".to_string(),
            )
        };
        MmrError {
            raw_os_error: code,
            message: detail,
            public_message: public,
        }
    }

    fn from_ioctl_io(err: io::Error) -> Self {
        let code = err.raw_os_error();
        let reason = match code {
            Some(libc::EFAULT) => "register read rejected by kernel (EFAULT)".to_string(),
            Some(libc::ENODEV) => "GPU device unavailable (ENODEV)".to_string(),
            Some(libc::EIO) => "GPU register I/O error (EIO)".to_string(),
            _ => format!("register read failed: {err}"),
        };
        MmrError {
            raw_os_error: code,
            message: reason.clone(),
            public_message: reason,
        }
    }
}

/// Read-only render-node handle for polling the closed GFX12 allowlist.
/// Dropping this value closes the file descriptor immediately.
pub struct Gfx12MmrReader {
    fd: OwnedFd,
    target: Gfx12Target,
}

impl Gfx12MmrReader {
    /// Opens `/dev/dri/<render_node>` with `O_RDONLY | O_CLOEXEC | O_NONBLOCK`.
    /// Callers must only invoke this when the GFXOFF gate permits polling.
    pub fn open(target: Gfx12Target) -> Result<Self, MmrError> {
        if !is_valid_render_node_name(&target.render_node) {
            return Err(MmrError {
                raw_os_error: Some(libc::EINVAL),
                message: "invalid render node name".to_string(),
                public_message: "invalid render node name".to_string(),
            });
        }
        let path = format!("/dev/dri/{}", target.render_node);
        let c_path = CString::new(path).map_err(|_| MmrError {
            raw_os_error: Some(libc::EINVAL),
            message: "invalid render node path".to_string(),
            public_message: "invalid render node path".to_string(),
        })?;
        // SAFETY: c_path is NUL-terminated; O_RDONLY opens read-only only.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if raw_fd < 0 {
            return Err(MmrError::from_open_io(
                &target.render_node,
                io::Error::last_os_error(),
            ));
        }
        // SAFETY: raw_fd >= 0 was just opened exclusively for this reader.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        Ok(Gfx12MmrReader { fd, target })
    }

    pub fn target(&self) -> &Gfx12Target {
        &self.target
    }

    /// Reads all 9 allowlisted GFX12 status registers in 6 batched ioctls.
    pub fn read_sample(&self) -> Result<RawGfx12Sample, MmrError> {
        let mut words = [0u32; 9];
        let mut has_sdma0 = false;
        let mut has_sdma1 = false;
        for batch in GFX12_ALLOWLIST {
            let base = match batch.block {
                IpBlock::Gc => Some(self.target.gc_base),
                IpBlock::Sdma0 => self.target.sdma0_base,
                IpBlock::Sdma1 => self.target.sdma1_base,
            };
            let Some(seg0_base) = base else {
                continue;
            };
            let Some(dword_offset) = seg0_base.checked_add(batch.rel_dword_offset) else {
                return Err(MmrError {
                    raw_os_error: Some(libc::EINVAL),
                    message: "register offset overflow".to_string(),
                    public_message: "register offset overflow".to_string(),
                });
            };
            let count = batch.count as usize;
            let dst = &mut words[batch.slot_start..batch.slot_start + count];
            let info = DrmAmdgpuInfo {
                return_pointer: dst.as_mut_ptr() as u64,
                return_size: (count * size_of::<u32>()) as u32,
                query: AMDGPU_INFO_READ_MMR_REG,
                read_mmr_reg: ReadMmrRegPayload {
                    dword_offset,
                    count: batch.count,
                    instance: MMR_BROADCAST_INSTANCE,
                    flags: 0,
                },
            };
            // SAFETY: info points to stack-allocated dst of exact return_size bytes
            // and uses the read-only AMDGPU_INFO_READ_MMR_REG query on an open DRM FD.
            let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), DRM_IOCTL_AMDGPU_INFO, &info) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                // Keep GRBM working if a SKU rejects optional SDMA status reads.
                if matches!(batch.block, IpBlock::Sdma0 | IpBlock::Sdma1)
                    && err.raw_os_error() == Some(libc::EFAULT)
                {
                    continue;
                }
                return Err(MmrError::from_ioctl_io(err));
            }
            match batch.block {
                IpBlock::Sdma0 => has_sdma0 = true,
                IpBlock::Sdma1 => has_sdma1 = true,
                IpBlock::Gc => {}
            }
        }
        Ok(RawGfx12Sample {
            grbm_status2: words[0],
            grbm_status: words[1],
            grbm_status_se: [words[2], words[3], words[4], words[5]],
            cp_cpc_busy_stat: words[6],
            sdma0_status: has_sdma0.then_some(words[7]),
            sdma1_status: has_sdma1.then_some(words[8]),
        })
    }

    /// Reads read-only chip topology via `AMDGPU_INFO_DEV_INFO` on this
    /// already-open `O_RDONLY` render node (never opens a descriptor).
    pub fn read_dev_info(&self) -> Result<ChipLayout, MmrError> {
        let mut raw = DrmAmdgpuInfoDevice::default();
        let info = DrmAmdgpuInfo {
            return_pointer: (&mut raw as *mut DrmAmdgpuInfoDevice) as u64,
            return_size: size_of::<DrmAmdgpuInfoDevice>() as u32,
            query: AMDGPU_INFO_DEV_INFO,
            read_mmr_reg: ReadMmrRegPayload {
                dword_offset: 0,
                count: 0,
                instance: 0,
                flags: 0,
            },
        };
        // SAFETY: info points to stack-allocated raw of exact return_size bytes
        // and uses the read-only AMDGPU_INFO_DEV_INFO query on an open DRM FD.
        let rc = unsafe { libc::ioctl(self.fd.as_raw_fd(), DRM_IOCTL_AMDGPU_INFO, &info) };
        if rc < 0 {
            return Err(MmrError::from_ioctl_io(io::Error::last_os_error()));
        }
        Ok(decode_dev_info(&raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn scratch_dir(label: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("home-server-dashboard-scratch")
            .join("test-gpu-mmr")
            .join(format!("{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    // -----------------------------------------------------------------------
    // 1. Pure bit-decoder tests: per-bit isolation for every unit
    // -----------------------------------------------------------------------

    type UnitBitCase = (u32, fn(&DecodedUnits) -> bool, &'static str);
    type SeBitCase = (u32, fn(&DecodedSe) -> bool, &'static str);

    #[test]
    fn grbm_status_single_bit_isolation() {
        let cases: [UnitBitCase; 11] = [
            (1 << 31, |u| u.gui, "gui"),
            (1 << 30, |u| u.cb, "cb"),
            (1 << 28, |u| u.cp_coh, "cp_coh"),
            (1 << 26, |u| u.db, "db"),
            (1 << 25, |u| u.pa, "pa"),
            (1 << 24, |u| u.sc, "sc"),
            (1 << 23, |u| u.bci, "bci"),
            (1 << 22, |u| u.spi, "spi"),
            (1 << 21, |u| u.ge, "ge"),
            (1 << 20, |u| u.sx, "sx"),
            (1 << 14, |u| u.ta, "ta"),
        ];
        for (bit, getter, name) in cases {
            let raw = RawGfx12Sample {
                grbm_status: bit,
                ..Default::default()
            };
            let d = decode_sample(&raw);
            assert!(getter(&d.units), "{name} should be active for {bit:#x}");
            for (other_bit, other_getter, other_name) in cases {
                if other_bit != bit {
                    assert!(
                        !other_getter(&d.units),
                        "{other_name} leaked when only {name} was set"
                    );
                }
            }
        }
    }

    #[test]
    fn grbm_status2_single_bit_isolation() {
        let cases: [UnitBitCase; 9] = [
            (1 << 30, |u| u.cpg, "cpg"),
            (1 << 29, |u| u.cpc, "cpc"),
            (1 << 28, |u| u.cpf, "cpf"),
            (1 << 27, |u| u.tcp, "tcp"),
            (1 << 26, |u| u.rlc, "rlc"),
            (1 << 21, |u| u.sdma, "sdma"),
            (1 << 20, |u| u.ea_link, "ea_link"),
            (1 << 16, |u| u.ea, "ea"),
            (1 << 15, |u| u.utcl2, "utcl2"),
        ];
        for (bit, getter, name) in cases {
            let raw = RawGfx12Sample {
                grbm_status2: bit,
                ..Default::default()
            };
            let d = decode_sample(&raw);
            assert!(getter(&d.units), "{name} should be active for {bit:#x}");
            for (other_bit, other_getter, other_name) in cases {
                if other_bit != bit {
                    assert!(
                        !other_getter(&d.units),
                        "{other_name} leaked when only {name} was set"
                    );
                }
            }
        }
    }

    #[test]
    fn cp_cpc_busy_stat_mec1_and_mec2_isolation() {
        for bit in 10..=13 {
            let d = decode_sample(&RawGfx12Sample {
                cp_cpc_busy_stat: 1 << bit,
                ..Default::default()
            });
            assert!(d.units.mec1, "mec1 bit {bit}");
            assert!(!d.units.mec2, "mec2 leaked on bit {bit}");
        }
        for bit in 26..=29 {
            let d = decode_sample(&RawGfx12Sample {
                cp_cpc_busy_stat: 1 << bit,
                ..Default::default()
            });
            assert!(d.units.mec2, "mec2 bit {bit}");
            assert!(!d.units.mec1, "mec1 leaked on bit {bit}");
        }
        // Unrelated bits must not activate MEC1 or MEC2.
        let d = decode_sample(&RawGfx12Sample {
            cp_cpc_busy_stat: !(CPC_MEC1_PIPES_MASK | CPC_MEC2_PIPES_MASK),
            ..Default::default()
        });
        assert!(!d.units.mec1 && !d.units.mec2);
    }

    #[test]
    fn sdma_status_inverted_idle_bit() {
        // Bit 0 == 1 means IDLE -> busy is false.
        let idle = decode_sample(&RawGfx12Sample {
            sdma0_status: Some(0x0000_0001),
            sdma1_status: Some(0x0000_ffff),
            ..Default::default()
        });
        assert!(!idle.units.sdma0);
        assert!(!idle.units.sdma1);

        // Bit 0 == 0 means BUSY -> busy is true.
        let busy0 = decode_sample(&RawGfx12Sample {
            sdma0_status: Some(0x0000_0000),
            sdma1_status: Some(0x0000_0001),
            ..Default::default()
        });
        assert!(busy0.units.sdma0);
        assert!(!busy0.units.sdma1);

        let busy1 = decode_sample(&RawGfx12Sample {
            sdma0_status: Some(0x0000_0001),
            sdma1_status: Some(0x0000_00fe),
            ..Default::default()
        });
        assert!(!busy1.units.sdma0);
        assert!(busy1.units.sdma1);

        // Missing SDMA word never reports phantom busy.
        let missing = decode_sample(&RawGfx12Sample::default());
        assert!(!missing.units.sdma0);
        assert!(!missing.units.sdma1);
    }

    #[test]
    fn grbm_status_se_single_bit_isolation_all_four_engines() {
        let cases: [SeBitCase; 13] = [
            (1 << 31, |s| s.cb, "cb"),
            (1 << 30, |s| s.db, "db"),
            (1 << 29, |s| s.sc, "sc"),
            (1 << 27, |s| s.spi, "spi"),
            (1 << 26, |s| s.sx, "sx"),
            (1 << 25, |s| s.ta, "ta"),
            (1 << 24, |s| s.pa, "pa"),
            (1 << 22, |s| s.bci, "bci"),
            (1 << 7, |s| s.pc, "pc"),
            (1 << 6, |s| s.gl1xcc, "gl1xcc"),
            (1 << 5, |s| s.gl1cc, "gl1cc"),
            (1 << 4, |s| s.tcp, "tcp"),
            (1 << 3, |s| s.utcl1, "utcl1"),
        ];
        for se_idx in 0..4 {
            for (bit, getter, name) in cases {
                let mut raw = RawGfx12Sample::default();
                raw.grbm_status_se[se_idx] = bit;
                let d = decode_sample(&raw);
                assert!(getter(&d.se[se_idx]), "SE{se_idx}.{name}");
                for (other_bit, other_getter, other_name) in cases {
                    if other_bit != bit {
                        assert!(
                            !other_getter(&d.se[se_idx]),
                            "SE{se_idx}.{other_name} leaked from {name}"
                        );
                    }
                }
                // Other SEs remain clean.
                for other_se in 0..4 {
                    if other_se != se_idx {
                        assert_eq!(d.se[other_se], DecodedSe::default());
                    }
                }
            }
        }
        // Clean-status bits 0..=2 (SC_CLEAN|DB_CLEAN|CB_CLEAN = 0x7) must not trigger busy.
        assert_eq!(decode_se(0x0000_0007), DecodedSe::default());
    }

    #[test]
    fn window_accumulator_computes_exact_percentages() {
        let mut acc = WindowAccumulator::default();
        assert!(acc.finish().is_none());
        // 50 samples: gui active in 25 (50.0%), se2.spi active in 1 (2.0%).
        for i in 0..50 {
            let mut raw = RawGfx12Sample {
                sdma0_status: Some(1),
                sdma1_status: Some(1),
                ..Default::default()
            };
            if i < 25 {
                raw.grbm_status = GRBM_GUI_ACTIVE;
            }
            if i == 0 {
                raw.grbm_status_se[2] = SE_SPI_BUSY;
            }
            acc.push(&raw);
        }
        let (units, se) = acc.finish().unwrap();
        assert_eq!(acc.samples(), 50);
        assert_eq!(units.gui, 50.0);
        assert_eq!(units.cpg, 0.0);
        assert_eq!(se[2].index, 2);
        assert_eq!(se[2].spi, 2.0);
        assert_eq!(se[0].spi, 0.0);
    }

    // -----------------------------------------------------------------------
    // 2. ip_discovery and render-node resolution tests
    // -----------------------------------------------------------------------

    #[test]
    fn discover_accepts_gfx12_and_parses_bases_and_render_node() {
        let dir = scratch_dir("gc12");
        write_file(&dir.join("ip_discovery/die/0/GC/0/major"), "12\n");
        write_file(&dir.join("ip_discovery/die/0/GC/0/minor"), "0\n");
        write_file(&dir.join("ip_discovery/die/0/GC/0/revision"), "1\n");
        write_file(
            &dir.join("ip_discovery/die/0/GC/0/base_addr"),
            "0x00001260\n0x0000A000\n",
        );
        write_file(
            &dir.join("ip_discovery/die/0/SDMA0/0/base_addr"),
            "0x00001260\n",
        );
        write_file(
            &dir.join("ip_discovery/die/0/SDMA1/0/base_addr"),
            "0x00001260\n",
        );
        fs::create_dir_all(dir.join("drm/card1")).unwrap();
        fs::create_dir_all(dir.join("drm/renderD128")).unwrap();

        let res = discover_gfx12(&dir);
        assert_eq!(
            res,
            DiscoveryResult::Supported(Gfx12Target {
                gc_version: "12.0.1".to_string(),
                gc_base: 0x1260,
                sdma0_base: Some(0x1260),
                sdma1_base: Some(0x1260),
                render_node: "renderD128".to_string(),
            })
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_rejects_gc_10_3_6_as_unsupported() {
        let dir = scratch_dir("gc10");
        write_file(&dir.join("ip_discovery/die/0/GC/0/major"), "10\n");
        write_file(&dir.join("ip_discovery/die/0/GC/0/minor"), "3\n");
        write_file(&dir.join("ip_discovery/die/0/GC/0/revision"), "6\n");
        write_file(
            &dir.join("ip_discovery/die/0/GC/0/base_addr"),
            "0x00001260\n",
        );
        fs::create_dir_all(dir.join("drm/renderD129")).unwrap();

        let res = discover_gfx12(&dir);
        assert_eq!(
            res,
            DiscoveryResult::Unsupported {
                gc_version: Some("10.3.6".to_string()),
                reason: "GFX12 (GC 12.x) only; this card is GC 10.3.6".to_string(),
            }
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_handles_missing_ip_discovery_cleanly() {
        let dir = scratch_dir("missing-ip");
        let res = discover_gfx12(&dir);
        assert_eq!(
            res,
            DiscoveryResult::Unsupported {
                gc_version: None,
                reason: "ip_discovery GC version not available".to_string(),
            }
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_node_validator_rejects_traversal_and_non_render_names() {
        assert!(is_valid_render_node_name("renderD128"));
        assert!(is_valid_render_node_name("renderD129"));
        for bad in [
            "",
            "renderD",
            "renderD128000",
            "card1",
            "../renderD128",
            "renderD128/../../kfd",
            "renderD12a",
            "kfd",
        ] {
            assert!(!is_valid_render_node_name(bad), "should reject {bad:?}");
        }
    }

    #[test]
    fn allowlist_covers_exact_nine_gfx12_registers() {
        let total: u32 = GFX12_ALLOWLIST.iter().map(|b| b.count).sum();
        assert_eq!(total, 9);
        assert_eq!(GFX12_ALLOWLIST.len(), 6);
        let base = 0x1260u32;
        let resolved: Vec<u32> = GFX12_ALLOWLIST
            .iter()
            .flat_map(|b| (0..b.count).map(move |i| base + b.rel_dword_offset + i))
            .collect();
        assert_eq!(
            resolved,
            vec![
                0x2002, // GRBM_STATUS2
                0x2004, // GRBM_STATUS
                0x2005, // GRBM_STATUS_SE0
                0x2006, // GRBM_STATUS_SE1
                0x200e, // GRBM_STATUS_SE2
                0x200f, // GRBM_STATUS_SE3
                0x2085, // CP_CPC_BUSY_STAT
                0x1284, // SDMA0_STATUS_REG
                0x1884, // SDMA1_STATUS_REG
            ]
        );
    }

    // -----------------------------------------------------------------------
    // 3. Dedicated source-guard test + mutation tests for src/gpu_mmr.rs
    // -----------------------------------------------------------------------

    fn before_tests(source: &str) -> &str {
        source.split("#[cfg(test)]").next().unwrap()
    }

    fn mmr_guard_violation(source: &str) -> Option<String> {
        const FORBIDDEN: [&str; 22] = [
            "O_RDWR",
            "O_WRONLY",
            "O_CREAT",
            "O_TRUNC",
            "O_APPEND",
            "OpenOptions",
            "fs::write",
            "File::create",
            "/dev/kfd",
            "/dev/dri/card",
            "Command",
            "process::",
            "amd-smi",
            "set_permissions",
            "remove_file",
            "remove_dir",
            "create_dir",
            "fs::copy",
            "fs::rename",
            "write_all",
            "set_len",
            "File::open",
        ];
        for needle in FORBIDDEN {
            if source.contains(needle) {
                return Some(format!("forbidden token: {needle}"));
            }
        }
        let lower = source.to_ascii_lowercase();
        if lower.contains("rocm") {
            return Some("forbidden token: rocm".to_string());
        }
        if lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "hip")
        {
            return Some("forbidden token: hip".to_string());
        }

        // Every /dev/ occurrence must be /dev/dri/ (render node only).
        for (idx, _) in source.match_indices("/dev/") {
            let tail = &source[idx..];
            if !tail.starts_with("/dev/dri/") {
                return Some("non-DRI /dev/ path".to_string());
            }
        }

        // Every AMDGPU_INFO_*, DRM_IOCTL_AMDGPU_*, and DRM_AMDGPU_* identifier
        // must belong to the closed two-query read-only allowlist.
        for ident in source.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            if ident.starts_with("AMDGPU_INFO_")
                && !matches!(ident, "AMDGPU_INFO_READ_MMR_REG" | "AMDGPU_INFO_DEV_INFO")
            {
                return Some(format!("disallowed AMDGPU_INFO constant: {ident}"));
            }
            if ident.starts_with("DRM_IOCTL_AMDGPU_") && ident != "DRM_IOCTL_AMDGPU_INFO" {
                return Some(format!("disallowed DRM_IOCTL constant: {ident}"));
            }
            if ident.starts_with("DRM_AMDGPU_") {
                return Some(format!("disallowed DRM_AMDGPU constant: {ident}"));
            }
        }

        // Every `query:` field assignment in a DrmAmdgpuInfo literal must name
        // one of the two allowlisted queries (blocks raw numeric query ids too).
        for line in source.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("query:") {
                let value = rest.trim().trim_end_matches(',');
                if !matches!(
                    value,
                    "u32" | "AMDGPU_INFO_READ_MMR_REG" | "AMDGPU_INFO_DEV_INFO"
                ) {
                    return Some(format!("disallowed ioctl query value: {value}"));
                }
            }
        }

        // Exactly one libc::open site and it must pass O_RDONLY.
        let open_sites: Vec<usize> = source
            .match_indices("libc::open(")
            .map(|(i, _)| i)
            .collect();
        if open_sites.len() != 1 {
            return Some(format!(
                "expected exactly 1 libc::open site, found {}",
                open_sites.len()
            ));
        }
        let open_snippet = &source[open_sites[0]..(open_sites[0] + 160).min(source.len())];
        if !open_snippet.contains("libc::O_RDONLY") {
            return Some("libc::open call missing libc::O_RDONLY".to_string());
        }

        // Exactly two libc::ioctl sites (MMR allowlist read + DEV_INFO read),
        // each passing DRM_IOCTL_AMDGPU_INFO, plus the GFX12_ALLOWLIST loop.
        let ioctl_sites: Vec<usize> = source
            .match_indices("libc::ioctl(")
            .map(|(i, _)| i)
            .collect();
        if ioctl_sites.len() != 2 {
            return Some(format!(
                "expected exactly 2 libc::ioctl sites, found {}",
                ioctl_sites.len()
            ));
        }
        for site in ioctl_sites {
            let ioctl_snippet = &source[site..(site + 120).min(source.len())];
            if !ioctl_snippet.contains("DRM_IOCTL_AMDGPU_INFO") {
                return Some("libc::ioctl call missing DRM_IOCTL_AMDGPU_INFO".to_string());
            }
        }
        if !source.contains("for batch in GFX12_ALLOWLIST") {
            return Some("missing GFX12_ALLOWLIST loop".to_string());
        }

        None
    }

    #[test]
    fn decode_dev_info_extracts_chip_layout_from_fixture_struct() {
        // RX 9070 XT values verified on 2026-11-27: 4 / 2 / 64 / 16 / 8 MiB / 64 MiB.
        let raw = DrmAmdgpuInfoDevice {
            device_id: 0x7550,
            num_shader_engines: 4,
            num_shader_arrays_per_engine: 2,
            cu_active_number: 64,
            num_rb_pipes: 16,
            gl2c_cache_size: 8 * 1024 * 1024,
            mall_size: 64 * 1024 * 1024,
            ..Default::default()
        };
        assert_eq!(
            decode_dev_info(&raw),
            ChipLayout {
                num_shader_engines: 4,
                num_shader_arrays_per_engine: 2,
                cu_active_number: 64,
                num_rb_pipes: 16,
                gl2c_cache_size: 8 * 1024 * 1024,
                mall_size: 64 * 1024 * 1024,
            }
        );
    }

    #[test]
    fn decode_dev_info_field_isolation_and_zero_default() {
        assert_eq!(
            decode_dev_info(&DrmAmdgpuInfoDevice::default()),
            ChipLayout::default()
        );
        let one_se = DrmAmdgpuInfoDevice {
            num_shader_engines: 1,
            ..Default::default()
        };
        assert_eq!(decode_dev_info(&one_se).num_shader_engines, 1);
        assert_eq!(decode_dev_info(&one_se).num_shader_arrays_per_engine, 0);
        assert_eq!(decode_dev_info(&one_se).cu_active_number, 0);
        assert_eq!(decode_dev_info(&one_se).num_rb_pipes, 0);
        assert_eq!(decode_dev_info(&one_se).gl2c_cache_size, 0);
        assert_eq!(decode_dev_info(&one_se).mall_size, 0);

        let large_mall = DrmAmdgpuInfoDevice {
            mall_size: 1u64 << 33,
            ..Default::default()
        };
        assert_eq!(decode_dev_info(&large_mall).mall_size, 1u64 << 33);
        assert_eq!(decode_dev_info(&large_mall).gl2c_cache_size, 0);
    }

    #[test]
    fn gpu_mmr_source_guard_passes() {
        let code = before_tests(include_str!("gpu_mmr.rs"));
        assert!(code.len() > 2000, "guard scanned too little");
        assert_eq!(mmr_guard_violation(code), None);
    }

    #[test]
    fn gpu_mmr_source_guard_fails_on_mutations() {
        let valid = before_tests(include_str!("gpu_mmr.rs"));
        assert_eq!(mmr_guard_violation(valid), None);

        let mutations = [
            ("O_RDWR", valid.replace("libc::O_RDONLY", "libc::O_RDWR")),
            (
                "O_WRONLY",
                valid.replace("libc::O_RDONLY", "libc::O_WRONLY"),
            ),
            (
                "OpenOptions",
                format!("{valid}\nlet _ = OpenOptions::new();"),
            ),
            (
                "fs::write",
                format!("{valid}\nlet _ = fs::write(\"a\", b\"\");"),
            ),
            (
                "File::create",
                format!("{valid}\nlet _ = File::create(\"a\");"),
            ),
            ("/dev/kfd", format!("{valid}\nlet _ = \"/dev/kfd\";")),
            (
                "/dev/dri/card",
                format!("{valid}\nlet _ = \"/dev/dri/card0\";"),
            ),
            ("Command", format!("{valid}\nlet _ = Command::new(\"x\");")),
            ("rocm", format!("{valid}\n// uses ROCm")),
            ("hip", format!("{valid}\n// calls hip driver")),
            ("amd-smi", format!("{valid}\n// runs amd-smi")),
            (
                "AMDGPU_INFO_SENSOR",
                format!("{valid}\nconst AMDGPU_INFO_SENSOR: u32 = 0x1d;"),
            ),
            (
                "AMDGPU_INFO_VRAM_GTT",
                format!("{valid}\nconst AMDGPU_INFO_VRAM_GTT: u32 = 0x14;"),
            ),
            (
                "raw numeric query id",
                format!("{valid}\nlet _ = DrmAmdgpuInfo {{\n    query: 0x1d,\n}};"),
            ),
            (
                "DRM_AMDGPU_CS",
                format!("{valid}\nconst DRM_AMDGPU_CS: u32 = 0x04;"),
            ),
            (
                "DRM_IOCTL_AMDGPU_CTX",
                format!("{valid}\nconst DRM_IOCTL_AMDGPU_CTX: u32 = 0;"),
            ),
            ("missing O_RDONLY", valid.replace("libc::O_RDONLY", "0")),
            (
                "third ioctl",
                format!(
                    "{valid}\nfn x() {{ unsafe {{ libc::ioctl(0, DRM_IOCTL_AMDGPU_INFO, 0) }}; }}"
                ),
            ),
        ];

        for (label, mutated) in mutations {
            assert!(
                mmr_guard_violation(&mutated).is_some(),
                "guard failed to catch mutation: {label}"
            );
        }
    }
}
