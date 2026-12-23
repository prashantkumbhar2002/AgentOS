//! Builds the guest crate for WebAssembly and tells the library where the result is.
//!
//! The guest holds QuickJS, which is C code. Its build needs the Rust target
//! `wasm32-wasip2` and the WASI SDK. The QuickJS binding downloads the SDK on
//! the first build.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

const TARGET: &str = "wasm32-wasip2";

fn main() {
    for input in [
        "guest/src",
        "guest/Cargo.toml",
        "guest/Cargo.lock",
        "wit",
        "build.rs",
    ] {
        println!("cargo:rerun-if-changed={input}");
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let target_dir = guest_target_dir(&out_dir);
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());

    let output = Command::new(cargo)
        .args(["build", "--release", "--target", TARGET])
        .args(["--manifest-path", "guest/Cargo.toml", "--target-dir"])
        .arg(&target_dir)
        // The flags of the host build are not the flags of the guest build.
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .output()
        .expect("cannot start cargo to build the sandbox guest");

    if !output.status.success() {
        panic!(
            "the sandbox guest did not build.\n\n{}\n\
             One-time setup:\n  rustup target add {TARGET}\n\
             The first build also downloads the WASI SDK. See sandbox/README.md.",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let wasm = target_dir
        .join(TARGET)
        .join("release")
        .join("sandbox_guest.wasm");
    assert!(wasm.exists(), "the guest build left no {}", wasm.display());
    println!("cargo:rustc-env=SANDBOX_GUEST_WASM={}", wasm.display());
}

/// One folder for every build profile: `<target>/sandbox-guest`.
///
/// `OUT_DIR` is `<target>/<profile>/build/<package>-<hash>/out`. A folder per
/// profile would download the WASI SDK and compile QuickJS once per profile.
fn guest_target_dir(out_dir: &Path) -> PathBuf {
    out_dir
        .ancestors()
        .nth(4)
        .map(|target| target.join("sandbox-guest"))
        .unwrap_or_else(|| out_dir.join("guest"))
}
