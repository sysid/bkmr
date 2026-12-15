// bkmr/build.rs
//! Links clang's compiler-rt into macOS builds that link onnxruntime statically.
//!
//! The prebuilt static onnxruntime that ort downloads contains a CoreML provider whose
//! `@available` checks call `___isPlatformVersionAtLeast`. Clang gets that symbol from
//! compiler-rt, but rustc links with `-nodefaultlibs`. Rust's std defines it too, yet with LTO
//! (`[profile.release] lto`) no Rust code calls it and std's copy is dropped, so the release link
//! fails. std's definition is weak, so the strong one from compiler-rt causes no clash in builds
//! without LTO.
//!
//! Builds with `system-ort` (Homebrew) load onnxruntime at runtime and link no CoreML code, so
//! this does nothing for them, nor for Linux.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CC");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let static_ort = env::var_os("CARGO_FEATURE_ORT_DOWNLOAD_BINARIES").is_some();
    if target_os != "macos" || !static_ort {
        return;
    }

    let compiler = env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let output = Command::new(&compiler)
        .arg("-print-resource-dir")
        .output()
        .unwrap_or_else(|e| panic!("running `{compiler} -print-resource-dir` failed: {e}"));
    assert!(
        output.status.success(),
        "`{compiler} -print-resource-dir` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let resource_dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let lib_dir = PathBuf::from(resource_dir).join("lib").join("darwin");
    assert!(
        lib_dir.join("libclang_rt.osx.a").is_file(),
        "clang's compiler-rt (libclang_rt.osx.a) is not in {}: it provides \
         ___isPlatformVersionAtLeast, which the static onnxruntime needs. Install the Xcode \
         command line tools, or build with --no-default-features --features system-ort.",
        lib_dir.display()
    );

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=clang_rt.osx");
}
