//! Puts the manifest `reason-network desktop` needs into the Windows program.

use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=src/desktop/windows.manifest");
    if env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|e| e == "msvc") {
        let root = env::var("CARGO_MANIFEST_DIR").unwrap();
        let manifest: PathBuf = [root.as_str(), "src", "desktop", "windows.manifest"].iter().collect();
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", manifest.display());
    }
}
