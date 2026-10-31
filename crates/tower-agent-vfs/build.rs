//! Feature-gated platform mount adapters.

fn main() {
    #[cfg(windows)]
    if std::env::var_os("CARGO_FEATURE_MOUNT_WINDOWS").is_some() {
        // WinFsp must be delay-loaded; the import library only contains the
        // delay-load helper. The DLL is resolved at runtime by the WinFsp installer.
        println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-x64.dll");
    }
}
