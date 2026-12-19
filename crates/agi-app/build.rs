use std::path::PathBuf;

/// On a clean Windows checkout `cargo clippy` / `cargo test` compile in the
/// debug profile without the bundled resources, and tauri-build rejects a
/// missing `bundle.resources` path before the crate is type-checked. Create
/// empty placeholders only for Windows debug builds; release builds still
/// require the real hook shim and llama.cpp runtime that package.ps1 stages.
fn ensure_windows_debug_resources() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let profile = std::env::var("PROFILE").unwrap_or_default();
    if target_os != "windows" || profile != "debug" {
        return;
    }

    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo"),
    );
    let resources = manifest_dir.join("resources");
    let bin = resources.join("bin");
    if !bin.exists() {
        std::fs::create_dir_all(&bin).expect("create placeholder resources/bin directory");
    }
    let hook = resources.join("agi-mizar-hook.exe");
    if !hook.exists() {
        std::fs::File::create(&hook).expect("create placeholder agi-mizar-hook.exe");
    }
}

fn main() {
    ensure_windows_debug_resources();
    tauri_build::build()
}
