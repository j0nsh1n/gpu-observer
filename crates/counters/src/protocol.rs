//! Wire protocol v1 for the `gpu-counters serve` Unix socket stream.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_SOCKET_DIR: &str = "/run/gpu-counters";
pub const DEFAULT_SOCKET_PATH: &str = "/run/gpu-counters/gpu-counters.sock";
pub const MAX_CLIENT_RX_BYTES: usize = 1024;

/// GC_EA_SE events 1/2/3/4 count in 32-byte units.
pub const EA_SE_UNIT_BYTES: u128 = 32;

/// Two counter pairs (L2->fabric and PCIe shader) alternate evenly, so each
/// half-window's raw bytes are scaled x2 to match the full `window_ms`.
pub const MULTIPLEX_SCALE: u128 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SampleState {
    Starting,
    Counting,
    Conflict,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    pub v: u32,
    pub t_ms: u64,
    pub window_ms: u32,
    pub slot: String,
    pub state: SampleState,
    pub l2_fabric_rd_bytes: Option<u64>,
    pub l2_fabric_wr_bytes: Option<u64>,
    pub pcie_shader_rd_bytes: Option<u64>,
    pub pcie_shader_wr_bytes: Option<u64>,
    pub multiplexed: bool,
    pub note: Option<String>,
}

impl Sample {
    pub fn starting(t_ms: u64, window_ms: u32, slot: &str) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            t_ms,
            window_ms,
            slot: slot.to_string(),
            state: SampleState::Starting,
            l2_fabric_rd_bytes: None,
            l2_fabric_wr_bytes: None,
            pcie_shader_rd_bytes: None,
            pcie_shader_wr_bytes: None,
            multiplexed: true,
            note: None,
        }
    }

    pub fn counting_l2(
        t_ms: u64,
        window_ms: u32,
        slot: &str,
        rd_bytes: u64,
        wr_bytes: u64,
    ) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            t_ms,
            window_ms,
            slot: slot.to_string(),
            state: SampleState::Counting,
            l2_fabric_rd_bytes: Some(rd_bytes),
            l2_fabric_wr_bytes: Some(wr_bytes),
            pcie_shader_rd_bytes: None,
            pcie_shader_wr_bytes: None,
            multiplexed: true,
            note: None,
        }
    }

    pub fn counting_pcie(
        t_ms: u64,
        window_ms: u32,
        slot: &str,
        rd_bytes: u64,
        wr_bytes: u64,
    ) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            t_ms,
            window_ms,
            slot: slot.to_string(),
            state: SampleState::Counting,
            l2_fabric_rd_bytes: None,
            l2_fabric_wr_bytes: None,
            pcie_shader_rd_bytes: Some(rd_bytes),
            pcie_shader_wr_bytes: Some(wr_bytes),
            multiplexed: true,
            note: None,
        }
    }

    pub fn conflict(t_ms: u64, window_ms: u32, slot: &str, note: impl Into<String>) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            t_ms,
            window_ms,
            slot: slot.to_string(),
            state: SampleState::Conflict,
            l2_fabric_rd_bytes: None,
            l2_fabric_wr_bytes: None,
            pcie_shader_rd_bytes: None,
            pcie_shader_wr_bytes: None,
            multiplexed: true,
            note: Some(note.into()),
        }
    }

    pub fn stopped(t_ms: u64, window_ms: u32, slot: &str, reason: impl Into<String>) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            t_ms,
            window_ms,
            slot: slot.to_string(),
            state: SampleState::Stopped,
            l2_fabric_rd_bytes: None,
            l2_fabric_wr_bytes: None,
            pcie_shader_rd_bytes: None,
            pcie_shader_wr_bytes: None,
            multiplexed: true,
            note: Some(reason.into()),
        }
    }

    pub fn to_json_line(&self) -> Result<String, String> {
        let mut s = serde_json::to_string(self).map_err(|e| format!("json encode failed: {e}"))?;
        s.push('\n');
        Ok(s)
    }
}

/// Converts a summed 32-instance GC_EA_SE count into time-multiplex-scaled bytes
/// (`raw_count * 32 * 2`), saturating at `u64::MAX`.
pub fn scale_multiplex_bytes(raw_count: u128) -> u64 {
    let scaled = raw_count
        .saturating_mul(EA_SE_UNIT_BYTES)
        .saturating_mul(MULTIPLEX_SCALE);
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_shape_matches_protocol_v1_exactly() {
        let l2 = Sample::counting_l2(1_700_000_000_123, 100, "0000:03:00.0", 6400, 3200);
        let line = l2.to_json_line().unwrap();
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);

        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        let obj = v.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "l2_fabric_rd_bytes",
                "l2_fabric_wr_bytes",
                "multiplexed",
                "note",
                "pcie_shader_rd_bytes",
                "pcie_shader_wr_bytes",
                "slot",
                "state",
                "t_ms",
                "v",
                "window_ms",
            ]
        );
        assert_eq!(v["v"], 1);
        assert_eq!(v["t_ms"], 1_700_000_000_123u64);
        assert_eq!(v["window_ms"], 100);
        assert_eq!(v["slot"], "0000:03:00.0");
        assert_eq!(v["state"], "counting");
        assert_eq!(v["l2_fabric_rd_bytes"], 6400);
        assert_eq!(v["l2_fabric_wr_bytes"], 3200);
        assert!(v["pcie_shader_rd_bytes"].is_null());
        assert!(v["pcie_shader_wr_bytes"].is_null());
        assert_eq!(v["multiplexed"], true);
        assert!(v["note"].is_null());

        let pcie = Sample::counting_pcie(1_700_000_000_173, 100, "0000:03:00.0", 1280, 2560);
        let pv: serde_json::Value = serde_json::from_str(&pcie.to_json_line().unwrap()).unwrap();
        assert!(pv["l2_fabric_rd_bytes"].is_null());
        assert!(pv["l2_fabric_wr_bytes"].is_null());
        assert_eq!(pv["pcie_shader_rd_bytes"], 1280);
        assert_eq!(pv["pcie_shader_wr_bytes"], 2560);

        let starting = Sample::starting(1, 100, "0000:03:00.0");
        let sv: serde_json::Value =
            serde_json::from_str(&starting.to_json_line().unwrap()).unwrap();
        assert_eq!(sv["state"], "starting");
        assert!(sv["note"].is_null());

        let conflict = Sample::conflict(2, 100, "0000:03:00.0", "CP_PERFMON_CNTL_1 changed");
        let cv: serde_json::Value =
            serde_json::from_str(&conflict.to_json_line().unwrap()).unwrap();
        assert_eq!(cv["state"], "conflict");
        assert_eq!(cv["note"], "CP_PERFMON_CNTL_1 changed");

        let stopped = Sample::stopped(3, 100, "0000:03:00.0", "signal");
        let stv: serde_json::Value =
            serde_json::from_str(&stopped.to_json_line().unwrap()).unwrap();
        assert_eq!(stv["state"], "stopped");
        assert_eq!(stv["note"], "signal");
    }

    #[test]
    fn multiplex_scaling_multiplies_by_32_bytes_and_2x() {
        assert_eq!(scale_multiplex_bytes(0), 0);
        assert_eq!(scale_multiplex_bytes(1), 64);
        assert_eq!(scale_multiplex_bytes(1_000_000), 64_000_000);
        // 50 ms at 700 GB/s = 35 GB raw = 35_000_000_000 / 32 = 1_093_750_000 counts.
        // Scaled x2 -> 70 GB per 100 ms window -> 700 GB/s.
        let counts_50ms = 35_000_000_000u128 / 32;
        let scaled = scale_multiplex_bytes(counts_50ms);
        assert_eq!(scaled, 70_000_000_000);
        let rate_gbps = (scaled as f64) / (100.0 / 1000.0) / 1e9;
        assert!((rate_gbps - 700.0).abs() < 1e-6);

        assert_eq!(scale_multiplex_bytes(u128::MAX), u64::MAX);
    }
}
