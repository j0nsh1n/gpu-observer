//! Per-process GPU memory and engine usage reader from `/proc/<pid>/fdinfo`.
//!
//! Extracted from `home-server-dashboard` (`ecb1101`): `src/gpu.rs` (DRM
//! fdinfo parsing and per-process client deduplication), `src/gpu_rules.rs`
//! (engine busy share calculation and process ranking), and `src/main.rs`
//! (`active_gpu_slots` threshold check for the GFXOFF gate).
//!
//! Read-only: every function here only reads `/proc` files and inspects
//! symlink path text; nothing under the device directory is opened.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::clock::Millis;

/// An open device with only a few kilobytes is not using the GPU in any
/// way the overview should list.
pub const MIN_LISTED_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RateState {
    Ok,
    #[default]
    Pending,
    Na,
}

/// Share of one engine a program used since the last round.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Rate {
    pub state: RateState,
    pub percent: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct GpuProcess {
    pub pid: u32,
    /// Kernel process name (`comm`), never the command line.
    pub name: String,
    /// Resident video memory charged to this process. An image held by both
    /// a program and the desktop is counted for each of them.
    pub resident_bytes: u64,
    /// Filled by [`ProcessTracker`] from two rounds of `engine_clients`.
    pub gfx: Rate,
    pub compute: Rate,
    /// Cumulative engine time per DRM client, as read this round.
    #[serde(skip)]
    pub engine_clients: Vec<ClientEngine>,
}

/// Cumulative engine nanoseconds of one DRM client; `None` when the client
/// gives no usable line for that engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientEngine {
    pub client_id: u64,
    pub gfx_ns: Option<u64>,
    pub compute_ns: Option<u64>,
}

/// One GPU client inside a single process, already deduplicated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VramClient {
    pub pdev: String,
    pub client_id: u64,
    pub resident_bytes: u64,
    pub gfx_ns: Option<u64>,
    pub compute_ns: Option<u64>,
}

/// Reads one `fdinfo` record. Prefers `drm-resident-vram` (memory on the
/// card now). Older notes only have `drm-memory-vram`.
pub fn parse_fdinfo(text: &str) -> Option<VramClient> {
    let mut driver = false;
    let mut pdev = None;
    let mut client_id = None;
    let mut resident = None;
    let mut memory = None;
    let mut gfx_ns = None;
    let mut compute_ns = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "drm-driver" => driver = !value.is_empty(),
            "drm-pdev" => pdev = Some(value.to_string()),
            "drm-client-id" => client_id = value.parse().ok(),
            "drm-resident-vram" => resident = parse_drm_bytes(value),
            "drm-memory-vram" => memory = parse_drm_bytes(value),
            "drm-engine-gfx" => gfx_ns = parse_engine_ns(value),
            "drm-engine-compute" => compute_ns = parse_engine_ns(value),
            _ => {}
        }
    }
    if !driver {
        return None;
    }
    Some(VramClient {
        pdev: pdev?,
        client_id: client_id?,
        resident_bytes: resident.or(memory)?,
        gfx_ns,
        compute_ns,
    })
}

struct ClientTotals {
    name: String,
    clients: HashMap<u64, VramClient>,
}

/// Scans `proc_root` for processes holding DRM file descriptors belonging to
/// any PCI slot in `slots`, deduplicating clients per process and dropping
/// entries below [`MIN_LISTED_BYTES`].
pub fn collect_processes(
    proc_root: &Path,
    slots: &HashSet<String>,
) -> Result<HashMap<String, Vec<GpuProcess>>, String> {
    let entries =
        fs::read_dir(proc_root).map_err(|e| format!("can't read {}: {e}", proc_root.display()))?;
    let mut grouped: HashMap<(String, u32), ClientTotals> = HashMap::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let dir = entry.path();
        let name = fs::read_to_string(dir.join("comm"))
            .map(|text| clean_comm(&text))
            .unwrap_or_else(|_| "?".into());
        let Ok(fds) = fs::read_dir(dir.join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else {
                continue;
            };
            if !is_dri_node(&target) {
                continue;
            }
            let Ok(text) = fs::read_to_string(dir.join("fdinfo").join(fd.file_name())) else {
                continue;
            };
            let Some(client) = parse_fdinfo(&text) else {
                continue;
            };
            if !slots.contains(&client.pdev) {
                continue;
            }
            let totals = grouped
                .entry((client.pdev.clone(), pid))
                .or_insert_with(|| ClientTotals {
                    name: name.clone(),
                    clients: HashMap::new(),
                });
            // Every descriptor of a client repeats its totals: the first one
            // sets memory, a later one can only fill an engine line that the
            // first lacked.
            let kept = totals
                .clients
                .entry(client.client_id)
                .or_insert(client.clone());
            kept.gfx_ns = kept.gfx_ns.or(client.gfx_ns);
            kept.compute_ns = kept.compute_ns.or(client.compute_ns);
        }
    }

    let mut by_slot: HashMap<String, Vec<GpuProcess>> = HashMap::new();
    for ((slot, pid), totals) in grouped {
        let resident_bytes = totals.clients.values().fold(0_u64, |sum, client| {
            sum.saturating_add(client.resident_bytes)
        });
        if resident_bytes < MIN_LISTED_BYTES {
            continue;
        }
        let mut engine_clients: Vec<ClientEngine> = totals
            .clients
            .values()
            .map(|client| ClientEngine {
                client_id: client.client_id,
                gfx_ns: client.gfx_ns,
                compute_ns: client.compute_ns,
            })
            .collect();
        engine_clients.sort_by_key(|client| client.client_id);
        by_slot.entry(slot).or_default().push(GpuProcess {
            pid,
            name: totals.name,
            resident_bytes,
            engine_clients,
            ..GpuProcess::default()
        });
    }
    for processes in by_slot.values_mut() {
        processes.sort_by(|a, b| {
            b.resident_bytes
                .cmp(&a.resident_bytes)
                .then(a.pid.cmp(&b.pid))
        });
    }
    Ok(by_slot)
}

/// Convenience wrapper for scanning a single PCI slot.
pub fn collect_processes_for_slot(proc_root: &Path, slot: &str) -> Result<Vec<GpuProcess>, String> {
    let mut slots = HashSet::with_capacity(1);
    slots.insert(slot.to_string());
    let mut by_slot = collect_processes(proc_root, &slots)?;
    Ok(by_slot.remove(slot).unwrap_or_default())
}

/// A symlink target that points at a DRM device node (`dev/dri/...`). Only
/// the path text is looked at; nothing under the device directory is opened.
fn is_dri_node(target: &Path) -> bool {
    let names: Vec<_> = target
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => n.to_str(),
            _ => None,
        })
        .collect();
    names.windows(2).any(|pair| pair == ["dev", "dri"])
}

fn clean_comm(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "?".into()
    } else {
        cleaned
    }
}

/// The kernel writes KiB when it omits the unit.
fn parse_drm_bytes(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let number: u64 = parts.next()?.parse().ok()?;
    let multiplier = match parts.next().unwrap_or("KiB") {
        "KiB" => 1024,
        "MiB" => 1024 * 1024,
        "B" => 1,
        _ => return None,
    };
    number.checked_mul(multiplier)
}

/// `drm-engine-*` is cumulative nanoseconds: `12345 ns`. Any other unit, or
/// no number, is not a reading.
fn parse_engine_ns(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let number: u64 = parts.next()?.parse().ok()?;
    match parts.next() {
        Some("ns") if parts.next().is_none() => Some(number),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Per-process engine usage rates and GFXOFF gate activity signal
// ---------------------------------------------------------------------------

/// Share of one engine used between two cumulative readings. Pending when no
/// time passed, or the counter went down (a GPU reset). Never negative, never
/// above 100.
pub fn engine_percent(prev_ns: u64, cur_ns: u64, elapsed_ms: i64) -> Rate {
    if elapsed_ms <= 0 || cur_ns < prev_ns {
        return Rate::default();
    }
    let delta = (cur_ns - prev_ns) as f64;
    let wall_ns = elapsed_ms as f64 * 1_000_000.0;
    Rate {
        state: RateState::Ok,
        percent: Some((delta * 100.0 / wall_ns).min(100.0)),
    }
}

#[derive(Clone, Copy)]
enum Engine {
    Graphics,
    Compute,
}

fn engine_ns(client: &ClientEngine, engine: Engine) -> Option<u64> {
    match engine {
        Engine::Graphics => client.gfx_ns,
        Engine::Compute => client.compute_ns,
    }
}

type ClientKey = (u32, u64);

/// One program's share of one engine: the sum over its clients that were
/// also read last round. Na when no client reports the engine; pending when
/// no client has a previous reading, or any client's counter went down.
fn process_rate(
    process: &GpuProcess,
    engine: Engine,
    previous: &HashMap<ClientKey, ClientEngine>,
    elapsed_ms: i64,
) -> Rate {
    let mut reporting = false;
    let mut sum = 0.0;
    let mut compared = false;
    for client in &process.engine_clients {
        let Some(now_ns) = engine_ns(client, engine) else {
            continue;
        };
        reporting = true;
        let Some(before) = previous
            .get(&(process.pid, client.client_id))
            .and_then(|c| engine_ns(c, engine))
        else {
            continue;
        };
        let rate = engine_percent(before, now_ns, elapsed_ms);
        match rate.percent {
            Some(percent) => {
                sum += percent;
                compared = true;
            }
            None => return Rate::default(),
        }
    }
    if !reporting {
        Rate {
            state: RateState::Na,
            percent: None,
        }
    } else if compared {
        Rate {
            state: RateState::Ok,
            percent: Some(sum.min(100.0)),
        }
    } else {
        Rate::default()
    }
}

/// Graphics plus compute share; a rate that is not ok counts as nothing.
pub fn process_total(process: &GpuProcess) -> f64 {
    process.gfx.percent.unwrap_or(0.0) + process.compute.percent.unwrap_or(0.0)
}

/// Programs, busiest first (graphics plus compute), then by video memory.
fn rank(processes: &mut [GpuProcess]) {
    processes.sort_by(|a, b| {
        process_total(b)
            .total_cmp(&process_total(a))
            .then(b.resident_bytes.cmp(&a.resident_bytes))
            .then(a.pid.cmp(&b.pid))
    });
}

/// Returns every PCI slot where at least one process used at least
/// `threshold_percent` of the graphics or compute engine.
pub fn active_slots(
    by_slot: &HashMap<String, Vec<GpuProcess>>,
    threshold_percent: f64,
) -> HashSet<String> {
    let mut slots = HashSet::new();
    for (slot, processes) in by_slot {
        if slot.is_empty() {
            continue;
        }
        let busy = processes.iter().any(|p| {
            (p.gfx.state == RateState::Ok && p.gfx.percent.is_some_and(|v| v >= threshold_percent))
                || (p.compute.state == RateState::Ok
                    && p.compute.percent.is_some_and(|v| v >= threshold_percent))
        });
        if busy {
            slots.insert(slot.clone());
        }
    }
    slots
}

struct SlotHistory {
    at_ms: Millis,
    clients: HashMap<ClientKey, ClientEngine>,
}

/// Stateful two-round tracker that turns raw `/proc` DRM fdinfo scans into
/// ranked per-process engine percentages and GFXOFF gate activity signals.
#[derive(Default)]
pub struct ProcessTracker {
    previous: HashMap<String, SlotHistory>,
}

impl ProcessTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.previous.clear();
    }

    /// Reads `/proc` for `slots`, fills `gfx` and `compute` rates from the
    /// prior round, and ranks programs busiest-first then by resident VRAM.
    pub fn sample(
        &mut self,
        proc_root: &Path,
        slots: &HashSet<String>,
        now_ms: Millis,
    ) -> Result<HashMap<String, Vec<GpuProcess>>, String> {
        let mut by_slot = collect_processes(proc_root, slots)?;
        for slot in slots {
            let processes = by_slot.entry(slot.clone()).or_default();
            self.apply_rates(slot, processes, now_ms);
        }
        self.previous.retain(|slot, _| slots.contains(slot));
        Ok(by_slot)
    }

    /// Reads `/proc` for one PCI slot, computes engine rates, and returns
    /// ranked GPU-using programs.
    pub fn sample_slot(
        &mut self,
        proc_root: &Path,
        slot: &str,
        now_ms: Millis,
    ) -> Result<Vec<GpuProcess>, String> {
        let mut processes = collect_processes_for_slot(proc_root, slot)?;
        self.apply_rates(slot, &mut processes, now_ms);
        Ok(processes)
    }

    fn apply_rates(&mut self, slot: &str, processes: &mut [GpuProcess], now_ms: Millis) {
        let empty = HashMap::new();
        let (prev_clients, elapsed_ms) = match self.previous.get(slot) {
            Some(prev) => (&prev.clients, (now_ms as i64) - (prev.at_ms as i64)),
            None => (&empty, 0),
        };
        for process in processes.iter_mut() {
            process.gfx = process_rate(process, Engine::Graphics, prev_clients, elapsed_ms);
            process.compute = process_rate(process, Engine::Compute, prev_clients, elapsed_ms);
        }
        rank(processes);
        let mut next_clients = HashMap::new();
        for process in processes.iter() {
            for client in &process.engine_clients {
                next_clients.insert((process.pid, client.client_id), *client);
            }
        }
        self.previous.insert(
            slot.to_string(),
            SlotHistory {
                at_ms: now_ms,
                clients: next_clients,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const SLOT1: &str = "0000:03:00.0";
    const SLOT2: &str = "0000:04:00.0";

    const FDINFO: &str = "\
pos:\t0
drm-driver:\tamdgpu
drm-client-id:\t7
drm-pdev:\t0000:03:00.0
drm-memory-vram:\t99999 KiB
drm-resident-vram:\t2048 KiB
";

    fn scratch(label: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("home-server-dashboard-scratch")
            .join("test-gpu-fdinfo")
            .join(format!("{label}-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn write_client(
        proc_root: &Path,
        pid: u32,
        name: &str,
        fd: &str,
        slot: &str,
        client_id: u64,
        bytes: u64,
    ) {
        write_client_with(proc_root, pid, name, fd, slot, client_id, bytes, "");
    }

    #[allow(clippy::too_many_arguments)]
    fn write_client_with(
        proc_root: &Path,
        pid: u32,
        name: &str,
        fd: &str,
        slot: &str,
        client_id: u64,
        bytes: u64,
        extra: &str,
    ) {
        let dir = proc_root.join(pid.to_string());
        fs::create_dir_all(dir.join("fd")).unwrap();
        fs::create_dir_all(dir.join("fdinfo")).unwrap();
        fs::write(dir.join("comm"), format!("{name}\n")).unwrap();
        let link_path = dir.join("fd").join(fd);
        let _ = fs::remove_file(&link_path);
        symlink(format!("/dev/dri/card-{slot}"), link_path).unwrap();
        let kib = bytes / 1024;
        fs::write(
            dir.join("fdinfo").join(fd),
            format!(
                "drm-driver:\tamdgpu\ndrm-pdev:\t{slot}\ndrm-client-id:\t{client_id}\ndrm-resident-vram:\t{kib} KiB\n{extra}"
            ),
        )
        .unwrap();
    }

    #[test]
    fn fdinfo_prefers_resident_vram_and_ignores_a_repeated_total() {
        let client = parse_fdinfo(FDINFO).unwrap();
        assert_eq!(client.pdev, "0000:03:00.0");
        assert_eq!(client.client_id, 7);
        assert_eq!(client.resident_bytes, 2048 * 1024);
    }

    #[test]
    fn fdinfo_accepts_memory_vram_and_a_bare_kib_count() {
        let client = parse_fdinfo(
            "drm-driver:\tamdgpu\ndrm-pdev:\t0000:03:00.0\ndrm-client-id:\t1\ndrm-memory-vram:\t1536\n",
        )
        .unwrap();
        assert_eq!(client.resident_bytes, 1536 * 1024);
    }

    #[test]
    fn fdinfo_without_a_driver_or_vram_is_not_a_client() {
        assert!(parse_fdinfo("drm-pdev:\t0000:03:00.0\ndrm-client-id:\t1\n").is_none());
        assert!(
            parse_fdinfo("drm-driver:\tamdgpu\ndrm-pdev:\t0000:03:00.0\ndrm-client-id:\t1\n")
                .is_none()
        );
    }

    #[test]
    fn collect_processes_counts_each_client_once_and_drops_tiny_opens() {
        let root = scratch("tree");
        let proc_root = root.join("proc");
        // Two descriptors, one client: 2 MiB, not 4.
        write_client(
            &proc_root,
            42,
            "vivaldi-bin",
            "3",
            SLOT1,
            7,
            2 * 1024 * 1024,
        );
        write_client(
            &proc_root,
            42,
            "vivaldi-bin",
            "4",
            SLOT1,
            7,
            2 * 1024 * 1024,
        );
        // Two clients of 600 KiB add up to just over 1 MiB.
        write_client(&proc_root, 7, "shader", "1", SLOT1, 1, 600 * 1024);
        write_client(&proc_root, 7, "shader", "2", SLOT1, 2, 600 * 1024);
        // Below the listing threshold.
        write_client(&proc_root, 9, "tiny", "1", SLOT1, 3, 4 * 1024);
        // A non-GPU file is never opened, even if its note looks like VRAM.
        let other = proc_root.join("11");
        fs::create_dir_all(other.join("fd")).unwrap();
        fs::create_dir_all(other.join("fdinfo")).unwrap();
        fs::write(other.join("comm"), "sneaky\n").unwrap();
        symlink("/dev/null", other.join("fd").join("1")).unwrap();
        fs::write(other.join("fdinfo").join("1"), FDINFO).unwrap();
        // Another card, and a process whose fd directory cannot be listed.
        write_client(&proc_root, 3, "encoder", "1", SLOT2, 1, 3 * 1024 * 1024);
        let blocked = proc_root.join("5");
        fs::create_dir_all(&blocked).unwrap();
        fs::write(blocked.join("comm"), "hidden\n").unwrap();
        fs::write(blocked.join("fd"), "not a directory\n").unwrap();

        let slots: HashSet<String> = [SLOT1.to_string(), SLOT2.to_string()].into_iter().collect();
        let by_slot = collect_processes(&proc_root, &slots).unwrap();
        assert_eq!(
            by_slot[SLOT1]
                .iter()
                .map(|process| (process.pid, process.name.as_str(), process.resident_bytes))
                .collect::<Vec<_>>(),
            vec![
                (42, "vivaldi-bin", 2 * 1024 * 1024),
                (7, "shader", 1200 * 1024),
            ]
        );
        assert_eq!(by_slot[SLOT2].len(), 1);
        assert_eq!(by_slot[SLOT2][0].name, "encoder");
        assert_eq!(by_slot[SLOT2][0].resident_bytes, 3 * 1024 * 1024);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn engine_lines_are_read_with_the_memory() {
        let root = scratch("engine");
        let proc_root = root.join("proc");
        write_client_with(
            &proc_root,
            42,
            "game",
            "3",
            SLOT1,
            7,
            2 * 1024 * 1024,
            "drm-engine-gfx:\t12345 ns\ndrm-engine-compute:\t6 ns\n",
        );
        let processes = collect_processes_for_slot(&proc_root, SLOT1).unwrap();
        let p = &processes[0];
        assert_eq!(p.resident_bytes, 2 * 1024 * 1024);
        assert_eq!(
            p.engine_clients,
            vec![ClientEngine {
                client_id: 7,
                gfx_ns: Some(12345),
                compute_ns: Some(6)
            }]
        );
        assert_eq!(p.gfx, Rate::default());
        assert_eq!(p.compute.state, RateState::Pending);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_client_without_engine_lines_still_counts_its_memory() {
        let root = scratch("noengine");
        let proc_root = root.join("proc");
        write_client(&proc_root, 42, "game", "3", SLOT1, 7, 2 * 1024 * 1024);
        let processes = collect_processes_for_slot(&proc_root, SLOT1).unwrap();
        let p = &processes[0];
        assert_eq!(p.resident_bytes, 2 * 1024 * 1024);
        assert_eq!(p.engine_clients.len(), 1);
        assert_eq!(p.engine_clients[0].gfx_ns, None);
        assert_eq!(p.engine_clients[0].compute_ns, None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn engine_lines_that_are_not_nanoseconds_are_no_reading() {
        let client = parse_fdinfo(&format!(
            "{FDINFO}drm-engine-gfx:\tabc ns\ndrm-engine-compute:\t5 us\n"
        ))
        .unwrap();
        assert_eq!(client.gfx_ns, None);
        assert_eq!(client.compute_ns, None);
        let client = parse_fdinfo(&format!("{FDINFO}drm-engine-gfx:\t77\n")).unwrap();
        assert_eq!(client.gfx_ns, None);
    }

    #[test]
    fn two_descriptors_of_one_client_give_one_engine_entry() {
        let root = scratch("enginededupe");
        let proc_root = root.join("proc");
        let lines = "drm-engine-gfx:\t900 ns\n";
        for fd in ["3", "4"] {
            write_client_with(&proc_root, 42, "game", fd, SLOT1, 7, 2 * 1024 * 1024, lines);
        }
        let processes = collect_processes_for_slot(&proc_root, SLOT1).unwrap();
        let p = &processes[0];
        assert_eq!(p.resident_bytes, 2 * 1024 * 1024);
        assert_eq!(p.engine_clients.len(), 1);
        assert_eq!(p.engine_clients[0].gfx_ns, Some(900));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_later_descriptor_fills_an_engine_line_the_first_lacked() {
        let root = scratch("enginefill");
        let proc_root = root.join("proc");
        write_client(&proc_root, 42, "game", "3", SLOT1, 7, 2 * 1024 * 1024);
        write_client_with(
            &proc_root,
            42,
            "game",
            "4",
            SLOT1,
            7,
            2 * 1024 * 1024,
            "drm-engine-gfx:\t40 ns\ndrm-engine-compute:\t50 ns\n",
        );
        let processes = collect_processes_for_slot(&proc_root, SLOT1).unwrap();
        let p = &processes[0];
        assert_eq!(p.engine_clients.len(), 1);
        assert_eq!(p.engine_clients[0].gfx_ns, Some(40));
        assert_eq!(p.engine_clients[0].compute_ns, Some(50));
        assert_eq!(p.resident_bytes, 2 * 1024 * 1024);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tracker_computes_engine_rates_ranks_and_detects_active_slots() {
        let root = scratch("tracker");
        let proc_root = root.join("proc");
        // Round 1 at t = 1000 ms: idle browser (more VRAM) and game (less VRAM).
        write_client_with(
            &proc_root,
            10,
            "browser",
            "3",
            SLOT1,
            1,
            10 * 1024 * 1024,
            "drm-engine-gfx:\t100000000 ns\n",
        );
        write_client_with(
            &proc_root,
            20,
            "game",
            "3",
            SLOT1,
            2,
            4 * 1024 * 1024,
            "drm-engine-gfx:\t200000000 ns\n",
        );

        let mut tracker = ProcessTracker::new();
        let slots: HashSet<String> = [SLOT1.to_string()].into_iter().collect();
        let r1 = tracker.sample(&proc_root, &slots, 1_000).unwrap();
        assert_eq!(r1[SLOT1][0].name, "browser");
        assert_eq!(r1[SLOT1][0].gfx.state, RateState::Pending);
        assert_eq!(r1[SLOT1][0].compute.state, RateState::Na);
        assert!(active_slots(&r1, 5.0).is_empty());

        // Round 2 at t = 2000 ms (1 s elapsed): browser +10 ms (1%), game +250 ms (25%).
        write_client_with(
            &proc_root,
            10,
            "browser",
            "3",
            SLOT1,
            1,
            10 * 1024 * 1024,
            "drm-engine-gfx:\t110000000 ns\n",
        );
        write_client_with(
            &proc_root,
            20,
            "game",
            "3",
            SLOT1,
            2,
            4 * 1024 * 1024,
            "drm-engine-gfx:\t450000000 ns\n",
        );
        let r2 = tracker.sample(&proc_root, &slots, 2_000).unwrap();
        // Busiest program ranks first even with less VRAM.
        assert_eq!(r2[SLOT1][0].name, "game");
        assert_eq!(r2[SLOT1][0].gfx.state, RateState::Ok);
        assert!((r2[SLOT1][0].gfx.percent.unwrap() - 25.0).abs() < 1e-6);
        assert_eq!(r2[SLOT1][1].name, "browser");
        assert!((r2[SLOT1][1].gfx.percent.unwrap() - 1.0).abs() < 1e-6);
        assert!(active_slots(&r2, 5.0).contains(SLOT1));
        assert!(active_slots(&r2, 30.0).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    fn tree_hash(path: &Path, hasher: &mut std::collections::hash_map::DefaultHasher) {
        use std::hash::Hash;
        let mut entries: Vec<_> = fs::read_dir(path).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            entry.file_name().hash(hasher);
            if entry.path().is_dir() {
                tree_hash(&entry.path(), hasher);
            } else if entry.file_type().unwrap().is_symlink() {
                fs::read_link(entry.path()).unwrap().hash(hasher);
            } else {
                fs::read(entry.path()).unwrap().hash(hasher);
            }
        }
    }

    fn make_read_only(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        for entry in fs::read_dir(path).unwrap().flatten() {
            if entry.path().is_dir() {
                make_read_only(&entry.path());
            } else if !entry.file_type().unwrap().is_symlink() {
                fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o444)).unwrap();
            }
        }
    }

    #[test]
    fn reading_leaves_a_read_only_tree_unchanged() {
        use std::hash::Hasher;
        let root = scratch("readonly");
        let proc_root = root.join("proc");
        write_client(&proc_root, 42, "game", "3", SLOT1, 7, 2 * 1024 * 1024);
        make_read_only(&root);
        let hash = |root: &Path| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            tree_hash(root, &mut hasher);
            hasher.finish()
        };
        let before = hash(&root);
        let processes = collect_processes_for_slot(&proc_root, SLOT1).unwrap();
        assert_eq!(processes.len(), 1);
        assert_eq!(before, hash(&root));
        let _ = fs::remove_dir_all(&root);
    }

    fn before_tests(source: &str) -> &str {
        source.split("#[cfg(test)]").next().unwrap()
    }

    /// Why a piece of source is not allowed in the readers, or `None`.
    fn forbidden(source: &str) -> Option<&'static str> {
        const TEXT: [&str; 17] = [
            "fs::write",
            "File::create",
            "OpenOptions",
            "Command",
            "libc::",
            "/dev/",
            "amd-smi",
            "set_permissions",
            "remove_file",
            "remove_dir",
            "create_dir",
            "fs::copy",
            "fs::rename",
            "write_all",
            "set_len",
            "process::",
            "std::os::unix::fs",
        ];
        let lower = source.to_ascii_lowercase();
        if lower.contains("rocm") {
            return Some("rocm");
        }
        if lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "hip")
        {
            return Some("hip");
        }
        TEXT.into_iter().find(|needle| source.contains(needle))
    }

    #[test]
    fn the_readers_never_write_start_a_process_or_open_a_device() {
        for (name, source) in [
            ("fdinfo.rs", include_str!("fdinfo.rs")),
            ("gpu_table.rs", include_str!("gpu_table.rs")),
        ] {
            let code = before_tests(source);
            assert!(code.len() > 1000, "{name}: guard scanned too little");
            assert_eq!(forbidden(code), None, "{name}");
        }
    }

    #[test]
    fn the_source_guard_can_fail() {
        for bad in [
            "let f = OpenOptions::new();",
            "fs::write(p, b)",
            "std::process::Command::new(x)",
            "File::open(\"/dev/kfd\")",
            "run amd-smi",
            "use ROCm",
            "hipMalloc and HIP calls",
        ] {
            assert!(forbidden(bad).is_some(), "{bad}");
        }
        assert_eq!(forbidden("let ship = 1; // a relationship"), None);
    }
}
