//! Cargo build script for `iphone_media_ext` (`shell-ext`).
//!
//! Cargo runs this script before compiling the crate (similar to a Maven/Gradle
//! pre-compile build hook). On Windows MSVC toolchains it passes `exports.def`
//! directly to `link.exe` when linking the `cdylib` (`iphone_media_ext.dll`) so
//! the standard COM DLL entry points (`DllGetClassObject` and `DllCanUnloadNow`)
//! are exported as `PRIVATE` with zero `LNK4104` linker warnings.

use std::env;
use std::path::PathBuf;

/// Configures MSVC linker arguments so COM entry points are exported `PRIVATE`.
///
/// Emits Cargo build-script directives on stdout:
/// - `cargo:rerun-if-changed=...` so editing `exports.def` triggers a relink.
/// - `cargo:rustc-cdylib-link-arg=/DEF:...` (MSVC only) to attach the module
///   definition file strictly to the `cdylib` target (`iphone_media_ext.dll`),
///   leaving unit-test binaries and the `rlib` unaffected.
///
/// # Panics
/// Panics if Cargo's `CARGO_MANIFEST_DIR` environment variable is missing
/// (this variable is always populated by Cargo when invoking `build.rs`).
fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let def_path = manifest_dir.join("exports.def");
    println!("cargo:rerun-if-changed={}", def_path.display());

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-cdylib-link-arg=/DEF:{}", def_path.display());
    }
}
