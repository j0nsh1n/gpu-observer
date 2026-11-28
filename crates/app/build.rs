fn main() {
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "observer_live",
            "observer_mode",
            "observer_log",
            "app_info",
            "counters_enable",
        ]),
    ))
    .expect("failed to run tauri-build");
}
