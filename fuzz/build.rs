//! Links the fuzz targets with the entry point of libFuzzer on Windows.
//!
//! cargo-fuzz can do this by itself, but then it also asks every dependency that builds a DLL for a `main` function.
//! `titlecase` is such a dependency and fails to link.
//! The scripts therefore pass `--no-include-main-msvc`, and only the targets ask for the entry point here.

use std::env;

/// Add the linker argument for the MSVC toolchain.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|environment| environment == "msvc") {
        println!("cargo::rustc-link-arg-bins=/include:main");
    }
}
