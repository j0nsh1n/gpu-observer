# observer-core Provenance

- **Source repository:** `home-server-dashboard` (a local checkout; not included)
- **Source commit:** `ecb1101` (merge of GPU Observer Phase 1)
- **Drift check:** run `scripts/check-drift.sh` (compares every copied file against `ecb1101` and exits non-zero on any difference outside `crates/observer-core/provenance/*.diff`).

## File origins and intentional edits

### Unchanged copies (byte-for-byte identical to `ecb1101`)
- `crates/observer-core/src/gpu_table.rs` <- `ecb1101:src/gpu_table.rs`
- `crates/observer-core/tests/fixtures/gpu/card1/gpu_metrics` <- `ecb1101:tests/fixtures/gpu/card1/gpu_metrics`
- `crates/observer-core/tests/fixtures/gpu/card2/gpu_metrics` <- `ecb1101:tests/fixtures/gpu/card2/gpu_metrics`

### `crates/observer-core/src/gpu_mmr.rs` <- `ecb1101:src/gpu_mmr.rs`
Canonical diff: `crates/observer-core/provenance/gpu_mmr.rs.diff`.
Intentional edits:
1. Added the second approved read-only DRM query `AMDGPU_INFO_DEV_INFO` (`0x16`), `DrmAmdgpuInfoDevice` (exact 440-byte kernel ABI struct with compile-time size and field offset assertions matching `/usr/include/drm/amdgpu_drm.h:1433-1542`), `ChipLayout` (`num_shader_engines`, `num_shader_arrays_per_engine`, `cu_active_number`, `num_rb_pipes`, `gl2c_cache_size`, `mall_size`), pure parser `decode_dev_info`, and `Gfx12MmrReader::read_dev_info` (reuses the already-open `O_RDONLY` render-node descriptor; never opens a descriptor).
2. Updated the module doc comment and `mmr_guard_violation` source guard so `AMDGPU_INFO_READ_MMR_REG` and `AMDGPU_INFO_DEV_INFO` are the only two allowed queries (checked both by identifier prefix and by `query:` field assignments, with exactly 2 `ioctl` sites and still exactly 1 `O_RDONLY` render-node open site).
3. Extended mutation tests to verify that a third `AMDGPU_INFO_*` query, a raw numeric `query:` id, or a third `libc::ioctl(` call fails the source guard, and added fixture-struct unit tests for `decode_dev_info`.

### `crates/observer-core/src/observer.rs` <- `ecb1101:src/gpu_observer.rs`
Canonical diff: `crates/observer-core/provenance/observer.rs.diff`.
Intentional edits:
1. Removed all HTTP/axum routes (`routes`, `get_live_route`, `post_observer_route`, `post_log_route`, `parse_live_query`, request/error bodies), `audio_switch` guards, `std::net` imports, and the four axum/tokio HTTP route tests. Kept `ObserverControlState`, `is_valid_slot`, the worker loop, `GfxOffGate`, ring buffer, `CsvLogger`, and all non-HTTP tests.
2. Switched `crate::energy::{Date, DayClock, LibcClock, fixed_offset}` and `crate::snapshot::{Millis, now_millis}` imports to `crate::clock`.
3. Changed `default_log_dir()` to `$XDG_STATE_HOME/gpu-observer/gpu-logs/` (fallback `$HOME/.local/state/gpu-observer/gpu-logs/`) via a new `default_log_dir_for(app_name)` helper so the dashboard can keep its own state folder later.
4. Added optional `read_dev_info` to `MmrBackend` (implemented in `RealMmrBackend` via the already-open `Gfx12MmrReader`) and wired `chip_layout: Option<ChipLayout>` into `ObserverEngine`, `SharedState`, and `LiveResponse`. `ObserverEngine` queries `DEV_INFO` at most once when the gate opens the render node for normal sampling, caches it across subsequent closes/reopens, and clears it on slot change or card disappearance.
5. Added public `GpuObserver` methods needed by the desktop app: `mode()`, `logging_status()`, `chip_layout()`, `list_programs()`, and `list_programs_from(proc_root)` (which computes ranked per-process GPU usage via `fdinfo::ProcessTracker` and feeds active slots >= `ACTIVE_BUSY_THRESHOLD` back into the GFXOFF gate), plus unit tests for `DEV_INFO` gating and the public API.
6. Added four optional trailing CSV columns (`ic_hit_est_pct`, `ic_hit_lower_bound_pct`, `pcie_shader_rd_gbps`, `pcie_shader_wr_gbps`, empty when absent), `CounterCsvValues`, `CounterCsvProvider`, `#[serde(skip)] counter_csv` on `ObserverFrame`, and `GpuObserver::set_counter_csv_provider` so live root-counter estimates can be recorded into CSV frames without opening sockets in `observer-core`.

### `crates/observer-core/src/clock.rs` <- `ecb1101:src/energy.rs` + `ecb1101:src/snapshot.rs`
Canonical diff: `crates/observer-core/provenance/clock.rs.diff`.
Intentional edits:
1. Extracted `Millis` and `now_millis` from `ecb1101:src/snapshot.rs` (lines 15–27) and `Date`, `DayClock`, `ZoneClock`, `fixed_offset`, `LibcClock`, plus their unit tests and `real_zone` test from `ecb1101:src/energy.rs` (lines 32–235, 1050–1135, 2141–2171).
2. Removed `Date::retention_start` (coupled to the dashboard's energy ledger constant `KEEP_MONTHS_BEFORE`) and added a `now_millis_is_nonzero` unit test.

### `crates/observer-core/src/fdinfo.rs` <- `ecb1101:src/gpu.rs` + `ecb1101:src/gpu_rules.rs`
Canonical diff: `crates/observer-core/provenance/fdinfo.rs.diff`.
Intentional edits:
1. Extracted the per-process `/proc/<pid>/fdinfo` reader (`MIN_LISTED_BYTES`, `RateState`, `Rate`, `GpuProcess`, `ClientEngine`, `VramClient`, `parse_fdinfo`, `collect_processes`, `is_dri_node`, `clean_comm`, `parse_drm_bytes`, `parse_engine_ns`) and its unit tests + read-only source guard from `ecb1101:src/gpu.rs`.
2. Extracted `engine_percent`, `process_rate`, `process_total`, and `rank` from `ecb1101:src/gpu_rules.rs` (lines 26–116).
3. Added `collect_processes_for_slot`, `active_slots` (matching `ecb1101:src/main.rs::active_gpu_slots`), and `ProcessTracker` for stateful two-round rate calculation and ranking, plus unit tests; updated the copied source guard test to inspect `fdinfo.rs` and `gpu_table.rs`.

### New crate entrypoint
- `crates/observer-core/src/lib.rs`: module declarations and public re-exports for `observer-core`.
