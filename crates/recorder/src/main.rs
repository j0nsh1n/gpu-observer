//! Headless CLI recorder (`gpu-observer-record`) over `observer-core`.

mod cli;
mod recorder;
mod signals;

use std::io;
use std::path::{Path, PathBuf};

use observer_core::observer::LinuxSysfsBackend;
use observer_core::{GpuObserver, LibcClock, SysfsBackend, SystemObserverClock, default_log_dir};

use crate::cli::{CliAction, Config};
use crate::recorder::{
    DEFAULT_DISCOVERY_TIMEOUT, DEFAULT_POLL_INTERVAL, EXIT_ERROR, EXIT_OK, EXIT_USAGE, RecordError,
    RunEnv, StopReason, run_recording,
};
use crate::signals::SignalKind;

fn main() {
    let code = run();
    std::process::exit(code);
}

fn check_system_card(wanted_slot: Option<&str>) -> Result<(), RecordError> {
    let cards = LinuxSysfsBackend::system().discover_cards();
    if cards.is_empty() {
        return Err(RecordError::runtime(
            "no AMD GPU card found under /sys/class/drm",
        ));
    }
    if let Some(wanted) = wanted_slot
        && !cards.iter().any(|c| c.slot == wanted)
    {
        let available: Vec<&str> = cards.iter().map(|c| c.slot.as_str()).collect();
        return Err(RecordError::runtime(format!(
            "GPU slot {wanted} not found (available: {})",
            available.join(", ")
        )));
    }
    Ok(())
}

fn run_config(config: &Config) -> i32 {
    if let Err(e) = signals::install_handlers() {
        eprintln!("gpu-observer-record: could not install signal handlers: {e}");
        return EXIT_ERROR;
    }

    let clock = SystemObserverClock;
    let day_clock = LibcClock;
    let env = RunEnv {
        clock: &clock,
        day_clock: &day_clock,
        proc_root: Some(Path::new("/proc")),
        poll_interval: DEFAULT_POLL_INTERVAL,
        discovery_timeout: DEFAULT_DISCOVERY_TIMEOUT,
    };

    let wanted_slot = config.slot.clone();
    let unused_log_dir = default_log_dir().unwrap_or_else(|| PathBuf::from("/nonexistent/unused"));
    let mut stdout = io::stdout();

    let result = run_recording(
        config,
        &env,
        move || {
            check_system_card(wanted_slot.as_deref())?;
            GpuObserver::spawn(unused_log_dir)
                .map_err(|e| RecordError::runtime(format!("could not start GPU observer: {e}")))
        },
        &mut stdout,
        &|| match signals::pending_signal() {
            Some(SignalKind::SigInt) => Some(StopReason::SigInt),
            Some(SignalKind::SigTerm) => Some(StopReason::SigTerm),
            None => None,
        },
    );

    match result {
        Ok(summary) => {
            if summary.reason.is_clean() {
                EXIT_OK
            } else {
                match summary.reason {
                    StopReason::CardDisappeared => {
                        eprintln!("gpu-observer-record: GPU card {} disappeared", summary.slot);
                    }
                    StopReason::WriteError(ref msg) => {
                        eprintln!("gpu-observer-record: CSV write error: {msg}");
                    }
                    _ => {}
                }
                EXIT_ERROR
            }
        }
        Err(err) => {
            eprintln!("gpu-observer-record: {}", err.message);
            err.exit_code
        }
    }
}

fn run() -> i32 {
    match cli::parse_args(std::env::args().skip(1)) {
        Ok(CliAction::Help) => {
            println!("{}", cli::usage());
            EXIT_OK
        }
        Ok(CliAction::Version) => {
            println!("gpu-observer-record {}", env!("CARGO_PKG_VERSION"));
            EXIT_OK
        }
        Ok(CliAction::Run(config)) => run_config(&config),
        Err(msg) => {
            eprintln!("gpu-observer-record: {msg}\n{}", cli::usage());
            EXIT_USAGE
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn recorder_never_takes_the_app_presence_lock() {
        // The app's lock pauses the dashboard and used to refuse recordings while the app was open (owner, 2026-11-29).
        let forbidden_lock = concat!("gpu-observer", ".lock");
        let forbidden_flock = concat!("libc::", "flock");
        let files = [
            ("main.rs", include_str!("main.rs")),
            ("cli.rs", include_str!("cli.rs")),
            ("recorder.rs", include_str!("recorder.rs")),
            ("signals.rs", include_str!("signals.rs")),
        ];
        for (name, src) in files {
            assert!(
                !src.contains(forbidden_lock),
                "{name} must not reference the app's presence lock"
            );
            assert!(
                !src.contains(forbidden_flock),
                "{name} must not take a flock"
            );
        }
    }

    #[test]
    fn recorder_source_never_opens_device_nodes_directly() {
        let forbidden_dev = concat!("/", "dev/");
        let forbidden_open = concat!("libc::", "open");
        let files = [
            ("main.rs", include_str!("main.rs")),
            ("cli.rs", include_str!("cli.rs")),
            ("recorder.rs", include_str!("recorder.rs")),
            ("signals.rs", include_str!("signals.rs")),
        ];
        for (name, src) in files {
            let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
            assert!(
                !prod.contains(forbidden_dev),
                "{name} must not reference device paths outside observer-core::gpu_mmr"
            );
            assert!(
                !prod.contains(forbidden_open),
                "{name} must not call libc open outside observer-core::gpu_mmr"
            );
        }
    }
}
