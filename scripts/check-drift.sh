#!/usr/bin/env bash
set -euo pipefail

# Checks copied observer-core files against home-server-dashboard at commit
# ecb1101. Prints only the documented intentional edits from PROVENANCE.md;
# exits non-zero if any undocumented difference is detected.

SOURCE_COMMIT="ecb1101"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
DASHBOARD_REPO="${1:-${DASHBOARD_REPO:-/home/jonathans/Projects/personal/home-server-dashboard}}"
PROV_DIR="$REPO_ROOT/crates/observer-core/provenance"

if ! git -C "$DASHBOARD_REPO" cat-file -e "${SOURCE_COMMIT}^{commit}" 2>/dev/null; then
    echo "ERROR: commit ${SOURCE_COMMIT} not found in ${DASHBOARD_REPO}" >&2
    exit 2
fi

status=0

check_identical_text() {
    local src_path="$1"
    local dst_rel="$2"
    local out
    if ! out="$(diff -u \
        -L "dashboard@${SOURCE_COMMIT}:${src_path}" \
        -L "observer-core:${dst_rel}" \
        <(git -C "$DASHBOARD_REPO" show "${SOURCE_COMMIT}:${src_path}") \
        "$REPO_ROOT/$dst_rel")"; then
        echo "DRIFT: ${dst_rel} differs from dashboard@${SOURCE_COMMIT}:${src_path} (expected identical):" >&2
        echo "$out" >&2
        status=1
    else
        echo "OK [identical] ${dst_rel} == dashboard@${SOURCE_COMMIT}:${src_path}"
    fi
}

check_identical_binary() {
    local src_path="$1"
    local dst_rel="$2"
    if ! cmp -s <(git -C "$DASHBOARD_REPO" show "${SOURCE_COMMIT}:${src_path}") "$REPO_ROOT/$dst_rel"; then
        echo "DRIFT: binary fixture ${dst_rel} differs from dashboard@${SOURCE_COMMIT}:${src_path}" >&2
        status=1
    else
        echo "OK [identical] ${dst_rel} == dashboard@${SOURCE_COMMIT}:${src_path}"
    fi
}

emit_source() {
    case "$1" in
        file) git -C "$DASHBOARD_REPO" show "${SOURCE_COMMIT}:$2" ;;
        clock)
            git -C "$DASHBOARD_REPO" show "${SOURCE_COMMIT}:src/snapshot.rs" | sed -n '15,27p'
            git -C "$DASHBOARD_REPO" show "${SOURCE_COMMIT}:src/energy.rs" | sed -n '32,235p;1050,1135p;2141,2171p'
            ;;
        fdinfo)
            git -C "$DASHBOARD_REPO" show "${SOURCE_COMMIT}:src/gpu.rs" | sed -n '21,23p;194,281p;777,942p'
            git -C "$DASHBOARD_REPO" show "${SOURCE_COMMIT}:src/gpu_rules.rs" | sed -n '26,116p'
            git -C "$DASHBOARD_REPO" show "${SOURCE_COMMIT}:src/gpu.rs" | sed -n '950,1066p;1537,1761p'
            ;;
        *)
            echo "ERROR: unknown source kind: $1" >&2
            return 2
            ;;
    esac
}

check_listed_diff() {
    local label_src="$1"
    local dst_rel="$2"
    local expected_diff_file="$3"
    local summary="$4"
    local kind="$5"
    local arg="${6:-}"

    local actual_diff
    actual_diff="$(diff -U 0 \
        -L "dashboard@${SOURCE_COMMIT}:${label_src}" \
        -L "observer-core:${dst_rel}" \
        <(emit_source "$kind" "$arg") \
        "$REPO_ROOT/$dst_rel" || true)"

    if [[ ! -f "$expected_diff_file" ]]; then
        echo "ERROR: missing provenance diff file ${expected_diff_file}" >&2
        status=1
        return
    fi

    local delta
    if ! delta="$(diff -u \
        -L "expected:${expected_diff_file##*/}" \
        -L "actual:${dst_rel}" \
        "$expected_diff_file" \
        <(printf '%s\n' "$actual_diff"))"; then
        echo "DRIFT: unexpected difference in ${dst_rel} beyond listed edits:" >&2
        echo "$delta" >&2
        status=1
    else
        echo "OK [listed edits only] ${dst_rel} <- dashboard@${SOURCE_COMMIT}:${label_src}"
        printf '%s\n' "$summary"
    fi
}

check_identical_text "src/gpu_table.rs" "crates/observer-core/src/gpu_table.rs"
check_identical_binary "tests/fixtures/gpu/card1/gpu_metrics" "crates/observer-core/tests/fixtures/gpu/card1/gpu_metrics"
check_identical_binary "tests/fixtures/gpu/card2/gpu_metrics" "crates/observer-core/tests/fixtures/gpu/card2/gpu_metrics"

check_listed_diff \
    "src/gpu_mmr.rs" \
    "crates/observer-core/src/gpu_mmr.rs" \
    "$PROV_DIR/gpu_mmr.rs.diff" \
    "  - Added read-only AMDGPU_INFO_DEV_INFO (0x16), DrmAmdgpuInfoDevice (440 B ABI asserts), ChipLayout, decode_dev_info, Gfx12MmrReader::read_dev_info
  - Updated source guard to allow exactly AMDGPU_INFO_READ_MMR_REG and AMDGPU_INFO_DEV_INFO (2 ioctl sites, query-field allowlist, extra mutation tests)
  - Added DEV_INFO fixture-struct parsing unit tests" \
    file "src/gpu_mmr.rs"

check_listed_diff \
    "src/gpu_observer.rs" \
    "crates/observer-core/src/observer.rs" \
    "$PROV_DIR/observer.rs.diff" \
    "  - Removed axum/HTTP routes, audio_switch guard, and HTTP route tests; switched energy/snapshot imports to crate::clock
  - Changed default_log_dir to gpu-observer/gpu-logs (added default_log_dir_for)
  - Wired read-only ChipLayout (DEV_INFO read on open, cached across close, cleared on slot switch) into MmrBackend, ObserverEngine, SharedState, LiveResponse, GpuObserver
  - Added GpuObserver public API helpers (mode, logging_status, chip_layout, list_programs, list_programs_from) and unit tests" \
    file "src/gpu_observer.rs"

check_listed_diff \
    "src/energy.rs+src/snapshot.rs(clock)" \
    "crates/observer-core/src/clock.rs" \
    "$PROV_DIR/clock.rs.diff" \
    "  - Extracted Date, DayClock, ZoneClock, fixed_offset, LibcClock (+ tests) from src/energy.rs and Millis, now_millis from src/snapshot.rs
  - Dropped Date::retention_start (energy-ledger specific) and added now_millis smoke test" \
    clock

check_listed_diff \
    "src/gpu.rs+src/gpu_rules.rs(fdinfo)" \
    "crates/observer-core/src/fdinfo.rs" \
    "$PROV_DIR/fdinfo.rs.diff" \
    "  - Extracted per-process fdinfo reader (+ tests + source guard) from src/gpu.rs and engine_percent/process_rate/rank from src/gpu_rules.rs
  - Added collect_processes_for_slot, active_slots, ProcessTracker, and tracker unit test" \
    fdinfo

# Ensure no untracked/unaccounted .rs files were added under crates/observer-core/src/
while IFS= read -r rs_file; do
    base="$(basename "$rs_file")"
    case "$base" in
        lib.rs|clock.rs|fdinfo.rs|gpu_mmr.rs|gpu_table.rs|observer.rs) ;;
        *)
            echo "DRIFT: unaccounted source file crates/observer-core/src/${base}" >&2
            status=1
            ;;
    esac
done < <(find "$REPO_ROOT/crates/observer-core/src" -maxdepth 2 -name '*.rs' | sort)

exit "$status"
