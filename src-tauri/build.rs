fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(
            tauri_build::AppManifest::new().commands(&["quit_app", "minimize_app"]),
        ),
    )
    .expect("failed to run tauri-build");
}