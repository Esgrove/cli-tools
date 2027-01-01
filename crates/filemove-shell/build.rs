//! Build script of the Explorer shell extension.
//!
//! It silences linker warning LNK4104, which asks for the COM entry points to be exported as `PRIVATE`.
//! That keyword only leaves them out of the import library, which nothing links against,
//! and Rust has no way to set it on an exported function.

use std::env;

/// Pass the linker option when building for the MSVC linker, which is the only one that knows it.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|environment| environment == "msvc") {
        println!("cargo::rustc-link-arg-cdylib=/IGNORE:4104");
    }
}
