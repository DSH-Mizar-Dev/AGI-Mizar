use std::path::{Path, PathBuf};
use std::process::Command;

fn emit_swift_sources(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                emit_swift_sources(&path);
            } else if path.extension().and_then(|value| value.to_str()) == Some("swift") {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
}

fn build_macos_swift_settings() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by cargo"),
    );
    let package = manifest_dir.join("../../native/macos/MizarSettingsMac");
    let package = package
        .canonicalize()
        .expect("MizarSettingsMac package exists");
    println!(
        "cargo:rerun-if-changed={}",
        package.join("Package.swift").display()
    );
    emit_swift_sources(&package.join("Sources"));

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let scratch = out_dir.join("swift-build");
    let profile = if std::env::var("PROFILE").as_deref() == Ok("release") {
        "release"
    } else {
        "debug"
    };
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let triple = match arch.as_str() {
        "aarch64" => "arm64-apple-macosx12.0",
        "x86_64" => "x86_64-apple-macosx12.0",
        other => panic!("unsupported MizarSettingsMac architecture: {other}"),
    };

    let status = Command::new("swift")
        .arg("build")
        .arg("--package-path")
        .arg(&package)
        .arg("--scratch-path")
        .arg(&scratch)
        .arg("--configuration")
        .arg(profile)
        .arg("--triple")
        .arg(triple)
        .arg("--product")
        .arg("MizarSettingsMac")
        .status()
        .expect("swift build is available on macOS");
    assert!(status.success(), "MizarSettingsMac Swift build failed");

    let library_dirs = [
        scratch.join(triple).join(profile),
        scratch.join(profile),
        scratch.join("arm64-apple-macosx12.0").join(profile),
        scratch.join("x86_64-apple-macosx12.0").join(profile),
    ];
    for dir in library_dirs {
        if dir.join("libMizarSettingsMac.a").exists() {
            println!("cargo:rustc-link-search=native={}", dir.display());
            break;
        }
    }
    println!("cargo:rustc-link-lib=static=MizarSettingsMac");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=SwiftUI");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=Combine");
    println!("cargo:rustc-link-lib=framework=QuartzCore");
    println!("cargo:rustc-link-lib=framework=UniformTypeIdentifiers");
    // The Rust linker does not inherit SwiftPM's search paths. Without the
    // active toolchain's Swift compatibility libraries and clang_rt.osx the
    // final agi-app link fails with `swiftCompatibility56` and
    // `___isPlatformVersionAtLeast` undefined symbols.
    for dir in macos_swift_link_dirs() {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }
    println!("cargo:rustc-link-arg=-lclang_rt.osx");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
}

fn command_stdout(command: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(command).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|text| text.trim().to_string())
}

fn macos_swift_link_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(swiftc) = command_stdout("xcrun", &["--find", "swiftc"]) {
        let swiftc = PathBuf::from(swiftc);
        if let Some(toolchain) = swiftc
            .parent()
            .and_then(|bin| bin.parent())
            .and_then(|usr| usr.parent())
        {
            let swift_libs = toolchain.join("usr/lib/swift/macosx");
            if swift_libs.is_dir() {
                dirs.push(swift_libs);
            }
        }
    }
    if let Some(resource_dir) = command_stdout("xcrun", &["clang", "-print-resource-dir"]) {
        let clang_runtime = PathBuf::from(resource_dir).join("lib/darwin");
        if clang_runtime.is_dir() {
            dirs.push(clang_runtime);
        }
    }
    dirs
}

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
    build_macos_swift_settings();
    tauri_build::build()
}
