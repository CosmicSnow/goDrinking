fn main() {
    // Keep the manifest dependency as ONE linker argument for both binaries.
    // cargo-xwin cannot transport flags containing spaces via RUSTFLAGS.
    if std::env::var("TARGET").as_deref() == Ok("x86_64-pc-windows-msvc") {
        println!("cargo:rustc-link-arg-bins=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'");
    }
    tauri_build::build()
}
