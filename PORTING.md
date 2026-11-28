# Porting notes: Windows

The window and page (`crates/app`, `crates/app/ui`) are ordinary Tauri 2 and should build on Windows with WebView2
once the Linux-only Tauri features (`x11`, `dbus`) are moved behind `cfg(target_os = "linux")`. Everything that reads
the card is Linux-only and needs a Windows replacement. The workspace does not compile on Windows as it stands:
several crates use `std::os::unix`. Items marked GUESS were not tried.

| Linux part | File | What it does | Windows direction |
|---|---|---|---|
| Register reader | `crates/observer-core/src/gpu_mmr.rs` | Read-only `DRM_IOCTL_AMDGPU_INFO` (`AMDGPU_INFO_READ_MMR_REG`, `AMDGPU_INFO_DEV_INFO`) on `/dev/dri/renderD*`: per-unit busy bits and the chip layout | No user-mode equivalent known; reading GPU registers on Windows needs a kernel driver or AMD's own tools (GUESS). A port would likely drop the per-unit bars and keep the rest. |
| Card telemetry | `crates/observer-core/src/gpu_table.rs`, `observer.rs` | Decodes sysfs `gpu_metrics` (clocks, temperatures, voltages, power, fan, throttle) and hwmon/VRAM files | AMD ADLX (AMD Device Library eXtra) for clocks, temperatures, power, fan, VRAM and GPU activity (GUESS: check which metrics ADLX exposes for the card). |
| Programs using the card | `crates/observer-core/src/fdinfo.rs` | Reads `/proc/<pid>/fdinfo` DRM usage per process | Windows "GPU Engine" performance counters (PDH) or D3DKMT queries (GUESS). |
| One-observer lock | `crates/app/src/presence.rs` | `flock` on `$XDG_RUNTIME_DIR/gpu-observer.lock` | A named mutex, or drop it (it only coordinates with a Linux home-server dashboard). |
| Local time | `crates/observer-core/src/clock.rs` | `libc::localtime_r` for CSV timestamps | Windows time zone APIs or a time crate. |
| Infinity Cache and PCIe counters | `crates/counters` (`gpu-counters`) | Root-only: programs GFX12 performance counters through debugfs `amdgpu_regs2`, holds GFXOFF via `amdgpu_gfxoff`, serves readings over a Unix socket | No Windows equivalent without a kernel driver; leave the crate out of the Windows build (GUESS: AMD's GPU Performance API may expose similar counters). |
| Counter reader and Enable button | `crates/app/src/counters.rs`, `crates/app/src/counters_enable.rs` | Reads the counter service's Unix socket; starts the service through `/usr/bin/pkexec` | Drop both on Windows, or put them behind `cfg(target_os = "linux")`; the page already shows "not measured" when no counters arrive. |
| Headless recorder | `crates/recorder` (`gpu-observer-record`) | CSV recorder for test scripts; same Linux readers plus `flock` | Follows whatever the app's port does; leave it out at first. |

The sampling gate (`GfxOffGate` in `observer.rs`) exists to let a Linux card enter GFXOFF; keep or simplify it as the
Windows data source allows. The chip diagram is drawn from data in `ui/diagram.js`, so a port can feed it whatever
subset of values it can read; parts with no data show as "not measured".
