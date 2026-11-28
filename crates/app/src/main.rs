//! Standalone Tauri 2 desktop window for GPU Observer.
//!
//! Reads the card in-process via `observer_core::GpuObserver` (no server, no
//! open port, no root). Exposes only five IPC commands, blocks external
//! navigation and new windows, enforces a single instance, and stops any
//! active CSV recording cleanly when closed.

mod counters;
mod counters_enable;
mod presence;
mod shell;
mod state;

use observer_core::{LoggingStatus, ObserverControlState, ObserverMode};
use tauri::webview::NewWindowResponse;
use tauri::{Manager, RunEvent, WindowEvent};

use crate::counters_enable::CountersEnableStatus;
use crate::state::{AppInfo, AppState, LogAction, ObserverLiveReply};

#[tauri::command]
fn observer_live(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    after: Option<u64>,
) -> ObserverLiveReply {
    let visible = window.is_visible().unwrap_or(false);
    let minimized = window.is_minimized().unwrap_or(true);
    let reply = state.observer_live(after, visible, minimized);
    let recording = reply.is_recording();
    if state.take_title_change(recording) {
        let _ = window.set_title(shell::window_title(recording));
    }
    reply
}

#[tauri::command]
fn observer_mode(state: tauri::State<'_, AppState>, mode: ObserverMode) -> ObserverControlState {
    state.observer_mode(mode)
}

#[tauri::command]
fn observer_log(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    action: LogAction,
) -> Result<LoggingStatus, String> {
    let status = state.observer_log(action)?;
    if state.take_title_change(status.active) {
        let _ = window.set_title(shell::window_title(status.active));
    }
    Ok(status)
}

#[tauri::command]
fn app_info(state: tauri::State<'_, AppState>) -> AppInfo {
    state.app_info()
}

#[tauri::command]
fn counters_enable(state: tauri::State<'_, AppState>) -> CountersEnableStatus {
    state.counters_enable()
}

fn main() {
    if let Err(error) = run() {
        eprintln!("gpu-observer: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Held for the whole run so the dashboard pauses its own observer while this app is open.
    let _presence = presence::default_lock_path().and_then(|path| match presence::acquire(&path) {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("gpu-observer: could not take {}: {error}", path.display());
            None
        }
    });
    let app_state = AppState::new_system()?;
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            observer_live,
            observer_mode,
            observer_log,
            app_info,
            counters_enable
        ])
        .setup(|app| {
            let window = tauri::WebviewWindowBuilder::new(
                app,
                "main",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title(shell::WINDOW_TITLE)
            .inner_size(1400.0, 900.0)
            .min_inner_size(800.0, 600.0)
            .on_navigation(|url| shell::allow_navigation(url.as_str()))
            .on_new_window(|_url, _features| NewWindowResponse::Deny)
            .on_download(|_webview, _event| false)
            .build()?;

            let handle = app.handle().clone();
            window.on_window_event(move |event| {
                if matches!(
                    event,
                    WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed
                ) {
                    handle.state::<AppState>().shutdown();
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())?;

    app.run(|app_handle, event| {
        if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
            app_handle.state::<AppState>().shutdown();
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    #[test]
    fn capability_lists_exactly_the_five_commands() {
        let raw = include_str!("../capabilities/observer.json");
        let parsed: serde_json::Value = serde_json::from_str(raw).expect("valid capability json");
        assert_eq!(parsed["identifier"], "observer");
        assert_eq!(parsed["windows"], serde_json::json!(["main"]));

        let perms: Vec<&str> = parsed["permissions"]
            .as_array()
            .expect("permissions array")
            .iter()
            .map(|v| v.as_str().expect("permission string"))
            .collect();
        assert_eq!(perms.len(), 5, "expected exactly 5 command permissions");
        let actual: BTreeSet<&str> = perms.into_iter().collect();
        let expected: BTreeSet<&str> = [
            "allow-observer-live",
            "allow-observer-mode",
            "allow-observer-log",
            "allow-app-info",
            "allow-counters-enable",
        ]
        .into_iter()
        .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn app_source_never_opens_device_nodes_directly() {
        let forbidden_dev = concat!("/", "dev/");
        let forbidden_open = concat!("libc::", "open");
        let files = [
            ("counters.rs", include_str!("counters.rs")),
            ("counters_enable.rs", include_str!("counters_enable.rs")),
            ("main.rs", include_str!("main.rs")),
            ("shell.rs", include_str!("shell.rs")),
            ("state.rs", include_str!("state.rs")),
        ];
        for (name, src) in files {
            // Restrict guard to non-test production code above `#[cfg(test)]`.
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

    #[test]
    fn tauri_config_enforces_single_capability_and_strict_csp() {
        let raw = include_str!("../tauri.conf.json");
        let cfg: serde_json::Value = serde_json::from_str(raw).expect("valid tauri.conf.json");
        assert_eq!(cfg["productName"], "GPU Observer");
        assert_eq!(cfg["app"]["withGlobalTauri"], true);
        assert_eq!(cfg["app"]["security"]["assetProtocol"]["enable"], false);
        assert_eq!(
            cfg["app"]["security"]["capabilities"],
            serde_json::json!(["observer"])
        );
        let csp = cfg["app"]["security"]["csp"].as_str().expect("csp string");
        assert!(csp.contains("default-src 'none'"));
        assert!(csp.contains("script-src 'self'"));
        assert!(csp.contains("connect-src ipc: http://ipc.localhost"));
    }
}
