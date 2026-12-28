fn main() {
    // `permissions/` defines the application's only command permission, `allow-ipc`. With an
    // application manifest present Tauri refuses every application command a capability does not
    // grant, so nothing is callable from a window by default.
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new()))
        .expect("the Tauri build script failed");
}
