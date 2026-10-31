//! Vendored WinFSP bindings build: use the checked-in pre-generated bindings
//! instead of requiring libclang at build time.

use std::{env, fs, path::PathBuf};

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    fs::copy("src/bindings.rs", out.join("bindings.rs")).expect("copy pre-generated bindings");

    let root = env::var("WINFSP_ROOT").unwrap_or_else(|_| {
        r"C:\Program Files (x86)\WinFsp".to_owned()
    });
    println!("cargo:rustc-link-search={root}/lib");
    println!("cargo:rustc-link-lib=dylib=delayimp");

    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let lib = match arch.as_str() {
        "x86_64" => "winfsp-x64",
        "x86" => "winfsp-x86",
        "aarch64" => "winfsp-a64",
        _ => panic!("unsupported WinFSP architecture: {arch}"),
    };
    println!("cargo:rustc-link-lib=dylib={lib}");
    println!("cargo:rustc-link-arg=/DELAYLOAD:{lib}.dll");
    println!("cargo:rerun-if-env-changed=WINFSP_ROOT");
}
