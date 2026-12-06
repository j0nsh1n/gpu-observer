# GPU Observer

A desktop window that shows what an AMD Radeon GPU is doing, live: a chip diagram of the card lit by how busy each
part is, per-unit busy bars, clocks, temperatures, power, VRAM, the programs using the card, and a button that records
every reading to a CSV file. Only tested on the RX 9070 XT (RDNA 4, gfx1201) under Linux.

It only reads. It opens the card's render node read-only, only while the GPU is busy (or you switch it to "Always on")
and the window is open, so an idle card can still power down. No root, no network.

## Platform

Linux with the `amdgpu` kernel driver. It has only been tested on the RX 9070 XT. The busy bars need a GFX12 (RDNA 4)
card; on other cards it should still show clocks, temperatures and power, but that is untested. It does not run on
Windows as is: see [PORTING.md](PORTING.md).

## Build (Linux)

Needs Rust 1.98 or newer and the Tauri 2 Linux libraries (WebKitGTK 4.1 and GTK 3 development packages, e.g.
`webkit2gtk4.1-devel gtk3-devel` on Fedora or `libwebkit2gtk-4.1-dev libgtk-3-dev` on Debian/Ubuntu).

```sh
cargo build --release --locked
./target/release/gpu-observer
```

Checks: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and
`node tests/page_fixture.js` (Node, no packages) for the page.

## Headless recorder (`gpu-observer-record`)

For unattended benchmarks and scripts, `gpu-observer-record` runs the same core without a window and writes the same
107-column CSV directly to a chosen file:

```sh
./target/release/gpu-observer-record --out run.csv [--duration SECONDS] [--mode auto|force-on] [--slot PCI] [--pid-file FILE]
```

- Prints `RECORDING file=... slot=... mode=...` on start and `STOPPED rows=... bytes=... reason=...` on stop, then
  exits `0` on `--duration` expiry, `SIGINT`, or `SIGTERM`.
- Takes no presence lock: it records while the desktop app is open, and the home-server dashboard keeps updating.
  Each one reads the card on its own, so two readers double the small sampling load described below.
- Refuses to overwrite an existing `--out` file (non-zero exit).
- Measurement note: register sampling reads MMR registers every 2 ms and keeps the card out of GFXOFF while the GPU is
  busy (or continuously with `--mode force-on`). That adds a small measurement load that test reports should mention.

## Layout

- `crates/observer-core`: the reader (render-node register reads, `gpu_metrics` decoding, per-process GPU usage) and
  the sampler, gate and CSV logger. No GUI code.
- `crates/app`: the Tauri window. `ui/` is plain HTML, CSS and JavaScript with no bundler and no network requests.
- `crates/recorder`: the headless `gpu-observer-record` CLI over `observer-core`.
- `crates/counters`: optional root-only `gpu-counters` helper for GFX12 (`GC 12.0.1`) hardware counters via
  `amdgpu_regs2` debugfs. `sudo ./target/release/gpu-counters serve --slot 0000:03:00.0` (or the app's "Enable
  Infinity Cache & PCIe" button via `pkexec /usr/local/libexec/gpu-counters`) streams time-multiplexed L2->fabric and
  shader-side PCIe byte counts over `/run/gpu-counters/gpu-counters.sock` (mode `0660`, group from `--group`,
  `SUDO_GID`, or `PKEXEC_UID`'s primary group), sleeps with GFXOFF released while no client is connected, enforces a
  15-minute idle TTL, a 500 ms register watchdog, profiler conflict detection (exit 3), and restores all registers on
  every exit. Connect with `./target/release/gpu-counters watch` or `socat - UNIX-CONNECT:/run/gpu-counters/gpu-counters.sock`.

Licence: MIT (see [LICENSE](LICENSE)).
