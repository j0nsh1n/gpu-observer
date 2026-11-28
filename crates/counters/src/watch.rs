//! Tiny Unix socket client for `gpu-counters watch`: reads protocol v1
//! newline-delimited JSON samples and prints either raw lines or GB/s rates.

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::protocol::{Sample, SampleState};

fn bytes_to_gbps(bytes: u64, window_ms: u32) -> f64 {
    if window_ms == 0 {
        return 0.0;
    }
    (bytes as f64) / (f64::from(window_ms) / 1000.0) / 1e9
}

fn fmt_rate(opt: Option<f64>) -> String {
    match opt {
        Some(v) => format!("{v:6.2} GB/s"),
        None => "   ---     ".to_string(),
    }
}

/// Connects to `socket_path` and prints samples until EOF, `max_count` reached,
/// or a terminal state (`stopped` / `conflict`).
pub fn run_watch(socket_path: &Path, max_count: Option<u64>, raw: bool) -> Result<(), String> {
    let stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("failed to connect to {}: {e}", socket_path.display()))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut seen: u64 = 0;

    // Hold last value per pair across alternating multiplexed samples (PROTOCOL.md).
    let mut last_l2_rd: Option<f64> = None;
    let mut last_l2_wr: Option<f64> = None;
    let mut last_pcie_rd: Option<f64> = None;
    let mut last_pcie_wr: Option<f64> = None;

    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("read error on {}: {e}", socket_path.display()))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let sample: Sample = serde_json::from_str(trimmed)
            .map_err(|e| format!("invalid protocol JSON '{trimmed}': {e}"))?;

        if raw {
            println!("{trimmed}");
        } else {
            if let Some(b) = sample.l2_fabric_rd_bytes {
                last_l2_rd = Some(bytes_to_gbps(b, sample.window_ms));
            }
            if let Some(b) = sample.l2_fabric_wr_bytes {
                last_l2_wr = Some(bytes_to_gbps(b, sample.window_ms));
            }
            if let Some(b) = sample.pcie_shader_rd_bytes {
                last_pcie_rd = Some(bytes_to_gbps(b, sample.window_ms));
            }
            if let Some(b) = sample.pcie_shader_wr_bytes {
                last_pcie_wr = Some(bytes_to_gbps(b, sample.window_ms));
            }

            let state_str = match sample.state {
                SampleState::Starting => "starting",
                SampleState::Counting => "counting",
                SampleState::Conflict => "conflict",
                SampleState::Stopped => "stopped",
            };
            let note_suffix = match sample.note.as_deref() {
                Some(n) => format!(" note={n}"),
                None => String::new(),
            };
            println!(
                "t={} slot={} state={} win={}ms L2 rd={} wr={} | PCIe(shader) rd={} wr={}{}",
                sample.t_ms,
                sample.slot,
                state_str,
                sample.window_ms,
                fmt_rate(last_l2_rd),
                fmt_rate(last_l2_wr),
                fmt_rate(last_pcie_rd),
                fmt_rate(last_pcie_wr),
                note_suffix
            );
        }

        seen += 1;
        if let Some(limit) = max_count
            && seen >= limit
        {
            break;
        }
        if matches!(sample.state, SampleState::Stopped | SampleState::Conflict) {
            break;
        }
    }

    Ok(())
}
