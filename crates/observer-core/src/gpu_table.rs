//! Decoder for the amdgpu `gpu_metrics` binary table (versions 1.3 and 2.1).
//!
//! Pure: bytes in, a typed reading out. The caller reads the file once and
//! passes at most what it read. Offsets follow the kernel's natural C layout
//! (`struct gpu_metrics_v1_3` and `v2_1` in `kgd_pp_interface.h`); both tables
//! are exactly 120 bytes. A table that does not match a known layout is
//! refused as a whole rather than read at guessed offsets.

/// Both supported tables are this long, header included.
const TABLE_SIZE: usize = 120;
const HEADER_SIZE: usize = 4;

/// Marks "not supported by this GPU" in a field of the matching width.
const NA_U16: u16 = 0xffff;
const NA_U32: u32 = 0xffff_ffff;
const NA_U64: u64 = u64::MAX;

/// Which kind of clock a table offers. Table 2.1 has `current_*` fields but
/// the firmware leaves them unsupported, so only the averages are used there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockKind {
    Current,
    Average,
}

/// A value read from the table, or the reason it is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value<T> {
    pub value: Option<T>,
    /// Set exactly when `value` is `None`.
    pub note: Option<&'static str>,
}

impl<T> Value<T> {
    fn some(value: T) -> Self {
        Value {
            value: Some(value),
            note: None,
        }
    }

    fn missing() -> Self {
        Value {
            value: None,
            note: Some("not supported by this GPU"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Throttle {
    /// Table 1.3 `indep_throttle_status`; `None` for 2.1 or when unsupported.
    pub indep: Option<u64>,
    /// `throttle_status` (u32) of the table; `None` when unsupported.
    pub raw32: Option<u32>,
    /// Driver names of the set bits of `indep`, in bit order. A bit with no
    /// known name appears as `unnamed bit N`.
    pub names: Vec<String>,
    /// False when the table gives no name source (2.1) or a set bit has no
    /// name; the page then shows the raw value.
    pub named: bool,
}

/// Extended fields present in `gpu_metrics` v1.3 (`struct gpu_metrics_v1_3`
/// in `kgd_pp_interface.h`). Every `0xffff` / `u64::MAX` sentinel decodes to
/// `None`, never a numeric placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableV13 {
    pub temp_edge_c: Option<u16>,
    pub temp_hotspot_c: Option<u16>,
    pub temp_mem_c: Option<u16>,
    pub temp_vrgfx_c: Option<u16>,
    pub temp_vrsoc_c: Option<u16>,
    pub temp_vrmem_c: Option<u16>,
    pub average_gfx_activity: Option<u16>,
    pub average_umc_activity: Option<u16>,
    pub average_mm_activity: Option<u16>,
    /// As reported by the card's SMU; never called true or wall power.
    pub average_socket_power_w: Option<u16>,
    pub energy_accumulator: Option<u64>,
    pub current_socclk_mhz: Option<u16>,
    pub current_vclk0_mhz: Option<u16>,
    pub current_dclk0_mhz: Option<u16>,
    pub current_fan_speed_rpm: Option<u16>,
    pub pcie_link_width: Option<u16>,
    /// Raw field in 0.1 GT/s units (e.g. 25 = 2.5 GT/s, 160 = 16.0 GT/s).
    pub pcie_link_speed_tenths_gts: Option<u16>,
    pub voltage_soc_mv: Option<u16>,
    pub voltage_gfx_mv: Option<u16>,
    pub voltage_mem_mv: Option<u16>,
}

impl TableV13 {
    pub fn pcie_speed_gts(&self) -> Option<f64> {
        self.pcie_link_speed_tenths_gts
            .map(|tenths| f64::from(tenths) / 10.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuTable {
    pub major: u8,
    pub minor: u8,
    pub core_clock_mhz: Value<u16>,
    pub core_clock_kind: ClockKind,
    pub memory_clock_mhz: Value<u16>,
    pub memory_clock_kind: ClockKind,
    pub throttle: Throttle,
    /// Populated for table version 1.3; `None` for 2.1.
    pub v1_3: Option<TableV13>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableReading {
    Ok(GpuTable),
    /// Never carries guessed values. `major`/`minor` are the header's, when
    /// a header could be read.
    Unsupported {
        version: Option<(u8, u8)>,
        reason: String,
    },
}

fn unsupported(version: Option<(u8, u8)>, reason: String) -> TableReading {
    TableReading::Unsupported { version, reason }
}

fn u16_at(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn u64_at(b: &[u8], off: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(a)
}

fn opt_u16(b: &[u8], off: usize) -> Option<u16> {
    match u16_at(b, off) {
        NA_U16 => None,
        v => Some(v),
    }
}

fn opt_u64(b: &[u8], off: usize) -> Option<u64> {
    match u64_at(b, off) {
        NA_U64 => None,
        v => Some(v),
    }
}

fn clock(b: &[u8], off: usize) -> Value<u16> {
    match opt_u16(b, off) {
        None => Value::missing(),
        Some(v) => Value::some(v),
    }
}

fn raw32(b: &[u8], off: usize) -> Option<u32> {
    match u32_at(b, off) {
        NA_U32 => None,
        v => Some(v),
    }
}

/// Names of the driver's ASIC-independent throttler bits
/// (`SMU_THROTTLER_*_BIT` in `amdgpu_smu.h`). Copied from the C++ study decoder
/// `watch_card_sysfs.h::throttle_name`, which cites a comparison with Linux
/// master on 2026-11-17. `amdgpu_smu.h` is not on this machine, so the names
/// are not checked here against the header itself.
const THROTTLE_NAMES: [(u8, &str); 34] = [
    (0, "PPT0"),
    (1, "PPT1"),
    (2, "PPT2"),
    (3, "PPT3"),
    (4, "SPL"),
    (5, "FPPT"),
    (6, "SPPT"),
    (7, "SPPT_APU"),
    (16, "TDC_GFX"),
    (17, "TDC_SOC"),
    (18, "TDC_MEM"),
    (19, "TDC_VDD"),
    (20, "TDC_CVIP"),
    (21, "EDC_CPU"),
    (22, "EDC_GFX"),
    (23, "APCC"),
    (32, "TEMP_GPU"),
    (33, "TEMP_CORE"),
    (34, "TEMP_MEM"),
    (35, "TEMP_EDGE"),
    (36, "TEMP_HOTSPOT"),
    (37, "TEMP_SOC"),
    (38, "TEMP_VR_GFX"),
    (39, "TEMP_VR_SOC"),
    (40, "TEMP_VR_MEM0"),
    (41, "TEMP_VR_MEM1"),
    (42, "TEMP_LIQUID0"),
    (43, "TEMP_LIQUID1"),
    (44, "VRHOT0"),
    (45, "VRHOT1"),
    (46, "PROCHOT_CPU"),
    (47, "PROCHOT_GFX"),
    (56, "PPM"),
    (57, "FIT"),
];

/// Byte offsets of the clocks the page shows, shared with the source labels.
pub const V1_3_CURRENT_GFXCLK: usize = 54;
pub const V1_3_CURRENT_UCLK: usize = 58;
pub const V2_1_AVERAGE_GFXCLK: usize = 64;
pub const V2_1_AVERAGE_UCLK: usize = 68;

/// Driver names for the set bits of `mask`, in bit order, and whether every
/// set bit had a name.
pub fn throttle_names(mask: u64) -> (Vec<String>, bool) {
    let mut names = Vec::new();
    let mut named = true;
    for bit in 0..64u8 {
        if mask & (1u64 << bit) == 0 {
            continue;
        }
        match THROTTLE_NAMES.iter().find(|(b, _)| *b == bit) {
            Some((_, n)) => names.push((*n).to_string()),
            None => {
                names.push(format!("unnamed bit {bit}"));
                named = false;
            }
        }
    }
    (names, named)
}

/// Decodes one `gpu_metrics` read. Refuses an unknown version, a header size
/// that is not 120, and a read that is shorter or longer than the header says.
pub fn decode(bytes: &[u8]) -> TableReading {
    if bytes.len() < HEADER_SIZE {
        return unsupported(None, "too short for a header".to_string());
    }
    let size = usize::from(u16_at(bytes, 0));
    let (format, content) = (bytes[2], bytes[3]);
    let version = Some((format, content));
    if !matches!((format, content), (1, 3) | (2, 1)) {
        return unsupported(version, format!("version {format}.{content} not known"));
    }
    if size != TABLE_SIZE {
        return unsupported(
            version,
            format!("size {size} does not match the {format}.{content} table ({TABLE_SIZE})"),
        );
    }
    if bytes.len() < size {
        return unsupported(version, format!("short read {} of {size}", bytes.len()));
    }
    if bytes.len() > size {
        return unsupported(
            version,
            format!("read {} bytes, header says {size}", bytes.len()),
        );
    }
    match (format, content) {
        (1, 3) => {
            let indep = opt_u64(bytes, 112);
            let (names, named) = indep.map_or((Vec::new(), true), throttle_names);
            let v1_3 = TableV13 {
                temp_edge_c: opt_u16(bytes, 4),
                temp_hotspot_c: opt_u16(bytes, 6),
                temp_mem_c: opt_u16(bytes, 8),
                temp_vrgfx_c: opt_u16(bytes, 10),
                temp_vrsoc_c: opt_u16(bytes, 12),
                temp_vrmem_c: opt_u16(bytes, 14),
                average_gfx_activity: opt_u16(bytes, 16),
                average_umc_activity: opt_u16(bytes, 18),
                average_mm_activity: opt_u16(bytes, 20),
                average_socket_power_w: opt_u16(bytes, 22),
                energy_accumulator: opt_u64(bytes, 24),
                current_socclk_mhz: opt_u16(bytes, 56),
                current_vclk0_mhz: opt_u16(bytes, 60),
                current_dclk0_mhz: opt_u16(bytes, 62),
                current_fan_speed_rpm: opt_u16(bytes, 72),
                pcie_link_width: opt_u16(bytes, 74),
                pcie_link_speed_tenths_gts: opt_u16(bytes, 76),
                voltage_soc_mv: opt_u16(bytes, 104),
                voltage_gfx_mv: opt_u16(bytes, 106),
                voltage_mem_mv: opt_u16(bytes, 108),
            };
            TableReading::Ok(GpuTable {
                major: 1,
                minor: 3,
                core_clock_mhz: clock(bytes, V1_3_CURRENT_GFXCLK),
                core_clock_kind: ClockKind::Current,
                memory_clock_mhz: clock(bytes, V1_3_CURRENT_UCLK),
                memory_clock_kind: ClockKind::Current,
                throttle: Throttle {
                    indep,
                    raw32: raw32(bytes, 68),
                    names,
                    named,
                },
                v1_3: Some(v1_3),
            })
        }
        _ => TableReading::Ok(GpuTable {
            major: 2,
            minor: 1,
            core_clock_mhz: clock(bytes, V2_1_AVERAGE_GFXCLK),
            core_clock_kind: ClockKind::Average,
            memory_clock_mhz: clock(bytes, V2_1_AVERAGE_UCLK),
            memory_clock_kind: ClockKind::Average,
            throttle: Throttle {
                indep: None,
                raw32: raw32(bytes, 108),
                names: Vec::new(),
                named: false,
            },
            v1_3: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD1: &[u8] = include_bytes!("../tests/fixtures/gpu/card1/gpu_metrics");
    const CARD2: &[u8] = include_bytes!("../tests/fixtures/gpu/card2/gpu_metrics");

    fn ok(r: TableReading) -> GpuTable {
        match r {
            TableReading::Ok(t) => t,
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    fn reason(r: TableReading) -> String {
        match r {
            TableReading::Unsupported { reason, .. } => reason,
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    fn with(base: &[u8], off: usize, patch: &[u8]) -> Vec<u8> {
        let mut v = base.to_vec();
        v[off..off + patch.len()].copy_from_slice(patch);
        v
    }

    fn u16le(off: usize, b: &[u8]) -> u16 {
        u16::from_le_bytes([b[off], b[off + 1]])
    }

    #[test]
    fn card1_decodes_1_3() {
        let t = ok(decode(CARD1));
        assert_eq!((t.major, t.minor), (1, 3));
        assert_eq!(t.core_clock_mhz, Value::some(21));
        assert_eq!(t.core_clock_kind, ClockKind::Current);
        assert_eq!(t.memory_clock_mhz, Value::some(456));
        assert_eq!(t.memory_clock_kind, ClockKind::Current);
        assert_eq!(t.throttle.raw32, Some(0));
        assert_eq!(t.throttle.indep, Some(0));
        assert!(t.throttle.names.is_empty());
        assert!(t.throttle.named);
        // Hand-decoded v1.3 Observer fields from tests/fixtures/gpu/card1/gpu_metrics.
        let v = t.v1_3.expect("table 1.3 populates extended fields");
        assert_eq!(v.temp_edge_c, Some(43));
        assert_eq!(v.temp_hotspot_c, Some(43));
        assert_eq!(v.temp_mem_c, Some(46));
        assert_eq!(v.temp_vrgfx_c, Some(51));
        assert_eq!(v.temp_vrsoc_c, Some(50));
        assert_eq!(v.temp_vrmem_c, Some(55));
        assert_eq!(v.average_gfx_activity, Some(4));
        assert_eq!(v.average_umc_activity, Some(3));
        assert_eq!(v.average_mm_activity, Some(0));
        assert_eq!(v.average_socket_power_w, Some(22));
        assert_eq!(v.energy_accumulator, Some(31_174_075));
        assert_eq!(v.current_socclk_mhz, Some(619));
        assert_eq!(v.current_vclk0_mhz, Some(25));
        assert_eq!(v.current_dclk0_mhz, Some(25));
        assert_eq!(v.current_fan_speed_rpm, Some(0));
        assert_eq!(v.pcie_link_width, Some(16));
        assert_eq!(v.pcie_link_speed_tenths_gts, Some(25));
        assert_eq!(v.pcie_speed_gts(), Some(2.5));
        assert_eq!(v.voltage_soc_mv, Some(822));
        assert_eq!(v.voltage_gfx_mv, Some(234));
        assert_eq!(v.voltage_mem_mv, Some(1250));
    }

    #[test]
    fn card1_fixture_matches_dump() {
        // Values read by hand from raw/gpu_metrics-card1.hex.
        assert_eq!(CARD1.len(), 120);
        assert_eq!(u16le(4, CARD1), 43);
        assert_eq!(u16le(6, CARD1), 43);
        assert_eq!(u16le(8, CARD1), 46);
        assert_eq!(u16le(16, CARD1), 4);
        assert_eq!(u16le(56, CARD1), 619);
        assert_eq!(u16le(60, CARD1), 25);
        assert_eq!(&CARD1[80..84], &[0xff; 4]);
        assert_eq!(&CARD1[96..104], &[0xff; 8]);
        assert_eq!(u16le(106, CARD1), 234);
        assert_eq!(u16le(108, CARD1), 1250);
        assert_eq!(&CARD1[0..4], &[0x78, 0x00, 0x01, 0x03]);
        // average_socket_power 22 W at offset 22
        assert_eq!(u16le(22, CARD1), 22);
    }

    #[test]
    fn card2_decodes_2_1() {
        let t = ok(decode(CARD2));
        assert_eq!((t.major, t.minor), (2, 1));
        assert_eq!(t.core_clock_mhz, Value::some(600));
        assert_eq!(t.core_clock_kind, ClockKind::Average);
        assert_eq!(t.memory_clock_mhz, Value::some(3000));
        assert_eq!(t.memory_clock_kind, ClockKind::Average);
        assert_eq!(t.throttle.raw32, Some(0x800));
        assert_eq!(t.throttle.indep, None);
        assert!(t.throttle.names.is_empty());
        assert!(!t.throttle.named);
        assert!(t.v1_3.is_none());
    }

    #[test]
    fn card2_fixture_matches_dump() {
        assert_eq!(CARD2.len(), 120);
        assert_eq!(&CARD2[0..4], &[0x78, 0x00, 0x02, 0x01]);
        assert_eq!(u16le(4, CARD2), 4475);
        assert_eq!(u16le(6, CARD2), 5125);
        assert_eq!(u16le(40, CARD2), 89);
        assert_eq!(u16le(64, CARD2), 600);
        assert_eq!(u16le(66, CARD2), 1200);
        assert_eq!(u16le(70, CARD2), 3000);
        assert!(CARD2[76..108].iter().all(|b| *b == 0xff));
    }

    #[test]
    fn current_clocks_of_2_1_are_unsupported() {
        assert_eq!(u16le(76, CARD2), 0xffff);
        assert_eq!(u16le(80, CARD2), 0xffff);
    }

    #[test]
    fn unknown_version() {
        let b = with(CARD1, 3, &[4]);
        match decode(&b) {
            TableReading::Unsupported { version, reason } => {
                assert_eq!(reason, "version 1.4 not known");
                assert_eq!(version, Some((1, 4)));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unknown_format() {
        let b = with(CARD1, 2, &[3, 0]);
        assert_eq!(reason(decode(&b)), "version 3.0 not known");
    }

    #[test]
    fn size_field_mismatch() {
        let b = with(CARD1, 0, &[0x77, 0x00]);
        assert_eq!(
            reason(decode(&b)),
            "size 119 does not match the 1.3 table (120)"
        );
    }

    #[test]
    fn size_field_larger() {
        let b = with(CARD1, 0, &[0x80, 0x00]);
        assert_eq!(
            reason(decode(&b)),
            "size 128 does not match the 1.3 table (120)"
        );
    }

    #[test]
    fn short_read() {
        assert_eq!(reason(decode(&CARD1[..119])), "short read 119 of 120");
    }

    #[test]
    fn long_read() {
        let mut b = CARD1.to_vec();
        b.push(0);
        assert_eq!(reason(decode(&b)), "read 121 bytes, header says 120");
    }

    #[test]
    fn header_only_or_empty() {
        assert_eq!(reason(decode(&[0x78, 0, 1])), "too short for a header");
        assert_eq!(reason(decode(&[])), "too short for a header");
        // A bare valid header is a short read, never a table.
        assert_eq!(reason(decode(&CARD1[..4])), "short read 4 of 120");
    }

    #[test]
    fn unsupported_u16() {
        let b = with(CARD1, 58, &[0xff, 0xff]);
        let t = ok(decode(&b));
        assert_eq!(t.memory_clock_mhz.value, None);
        assert_eq!(t.memory_clock_mhz.note, Some("not supported by this GPU"));
        assert_eq!(t.core_clock_mhz, Value::some(21));
    }

    #[test]
    fn unsupported_u32() {
        let b = with(CARD2, 108, &[0xff; 4]);
        assert_eq!(ok(decode(&b)).throttle.raw32, None);
    }

    #[test]
    fn unsupported_u64() {
        let b = with(CARD1, 112, &[0xff; 8]);
        let t = ok(decode(&b));
        assert_eq!(t.throttle.indep, None);
        assert!(t.throttle.names.is_empty());
    }

    #[test]
    fn throttle_names_single_bit() {
        let b = with(CARD1, 112, &[0x01]);
        let t = ok(decode(&b));
        assert_eq!(t.throttle.names, vec!["PPT0"]);
        assert_eq!(t.throttle.indep, Some(1));
        assert!(t.throttle.named);
    }

    #[test]
    fn throttle_bit_one_is_ppt1() {
        // Separates bit 0 from bit 1: a swapped pair would pass the test above.
        let b = with(CARD1, 112, &[0x02]);
        assert_eq!(ok(decode(&b)).throttle.names, vec!["PPT1"]);
    }

    #[test]
    fn throttle_two_bits() {
        let b = with(CARD1, 112, &[0x01, 0, 0, 0, 0x01]);
        assert_eq!(ok(decode(&b)).throttle.names, vec!["PPT0", "TEMP_GPU"]);
    }

    #[test]
    fn throttle_hotspot() {
        // bit 36 = byte 4, bit 4
        let b = with(CARD1, 112, &[0, 0, 0, 0, 0x10]);
        assert_eq!(ok(decode(&b)).throttle.names, vec!["TEMP_HOTSPOT"]);
    }

    #[test]
    fn throttle_high_bits() {
        // bit 56 = byte 7 bit 0, bit 57 = bit 1
        let b = with(CARD1, 112, &[0, 0, 0, 0, 0, 0, 0, 0x03]);
        assert_eq!(ok(decode(&b)).throttle.names, vec!["PPM", "FIT"]);
    }

    #[test]
    fn throttle_unnamed_bit() {
        let b = with(CARD1, 112, &[0x00, 0x01]);
        let t = ok(decode(&b));
        assert_eq!(t.throttle.names, vec!["unnamed bit 8"]);
        assert!(!t.throttle.named);
    }

    #[test]
    fn throttle_named_and_unnamed_mix() {
        let b = with(CARD1, 112, &[0x01, 0x01]);
        let t = ok(decode(&b));
        assert_eq!(t.throttle.names, vec!["PPT0", "unnamed bit 8"]);
        assert!(!t.throttle.named);
    }

    #[test]
    fn table_2_1_keeps_raw_value_unnamed() {
        // Bit 0 would be PPT0 in 1.3; 2.1 has no known name source.
        let b = with(CARD2, 108, &[0x01, 0, 0, 0]);
        let t = ok(decode(&b));
        assert_eq!(t.throttle.raw32, Some(1));
        assert!(t.throttle.names.is_empty());
        assert!(!t.throttle.named);
    }

    #[test]
    fn all_ff_body_probe() {
        for header in [[0x78, 0x00, 0x01, 0x03], [0x78, 0x00, 0x02, 0x01]] {
            let mut b = vec![0xff; 120];
            b[..4].copy_from_slice(&header);
            let t = ok(decode(&b));
            assert_eq!(t.core_clock_mhz.value, None);
            assert_eq!(t.memory_clock_mhz.value, None);
            assert_eq!(t.core_clock_mhz.note, Some("not supported by this GPU"));
            assert_eq!(t.throttle.raw32, None);
            assert_eq!(t.throttle.indep, None);
            assert!(t.throttle.names.is_empty());
            if t.major == 1 && t.minor == 3 {
                let v = t.v1_3.expect("1.3 returns TableV13");
                assert_eq!(v.temp_edge_c, None);
                assert_eq!(v.temp_hotspot_c, None);
                assert_eq!(v.temp_mem_c, None);
                assert_eq!(v.temp_vrgfx_c, None);
                assert_eq!(v.temp_vrsoc_c, None);
                assert_eq!(v.temp_vrmem_c, None);
                assert_eq!(v.average_gfx_activity, None);
                assert_eq!(v.average_umc_activity, None);
                assert_eq!(v.average_mm_activity, None);
                assert_eq!(v.average_socket_power_w, None);
                assert_eq!(v.energy_accumulator, None);
                assert_eq!(v.current_socclk_mhz, None);
                assert_eq!(v.current_vclk0_mhz, None);
                assert_eq!(v.current_dclk0_mhz, None);
                assert_eq!(v.current_fan_speed_rpm, None);
                assert_eq!(v.pcie_link_width, None);
                assert_eq!(v.pcie_link_speed_tenths_gts, None);
                assert_eq!(v.pcie_speed_gts(), None);
                assert_eq!(v.voltage_soc_mv, None);
                assert_eq!(v.voltage_gfx_mv, None);
                assert_eq!(v.voltage_mem_mv, None);
            }
        }
    }

    #[test]
    fn no_panic_on_random() {
        // xorshift64 with a fixed seed: no new dependency, same run every time.
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for i in 0..1000 {
            let len = (next() % 301) as usize;
            let mut b: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            // Half the inputs get a plausible header so the body is reached.
            if i % 2 == 0 && len >= 4 {
                b[..4].copy_from_slice(&[0x78, 0x00, 1 + (next() % 2) as u8, 3]);
            }
            let _ = decode(&b);
        }
    }
}
