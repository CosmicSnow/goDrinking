use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_PYROWAVE_EXPERIMENTAL");
    println!("cargo:rerun-if-env-changed=PYROWAVE_METAL_INCLUDE");
    println!("cargo:rerun-if-env-changed=PYROWAVE_METAL_LIB_DIR");
    if env::var_os("CARGO_FEATURE_PYROWAVE_EXPERIMENTAL").is_none() {
        return;
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        panic!("pyrowave-experimental is supported only for macOS targets");
    }

    let include = env::var_os("PYROWAVE_METAL_INCLUDE")
        .map(PathBuf::from)
        .expect("set PYROWAVE_METAL_INCLUDE to the trusted pinned checkout's metal directory");
    let lib_dir = env::var_os("PYROWAVE_METAL_LIB_DIR")
        .map(PathBuf::from)
        .expect("set PYROWAVE_METAL_LIB_DIR to the trusted PyroWave Metal dylib directory");
    if !include.join("pyrowave_metal.h").is_file()
        || !lib_dir.join("libpyrowave-metal.dylib").is_file()
    {
        panic!("PyroWave include/library paths must contain pyrowave_metal.h and libpyrowave-metal.dylib");
    }
    println!(
        "cargo:rerun-if-changed={}",
        include.join("pyrowave_metal.h").display()
    );
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let adapter_dir = manifest.join("src/pyrowave");
    println!(
        "cargo:rerun-if-changed={}",
        adapter_dir.join("adapter.h").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        adapter_dir.join("adapter.mm").display()
    );

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let object = out.join("pyrowave_adapter.o");
    let archive = out.join("libgolive_pyrowave_adapter.a");
    let source = adapter_dir.join("adapter.mm");
    run(
        Command::new("clang++")
            .arg("-std=c++14")
            .arg("-fobjc-arc")
            .arg("-c")
            .arg("-I")
            .arg(&adapter_dir)
            .arg("-I")
            .arg(&include)
            .arg(source)
            .arg("-o")
            .arg(&object),
        "compile PyroWave adapter",
    );
    run(
        Command::new("ar").arg("crus").arg(&archive).arg(&object),
        "archive PyroWave adapter",
    );
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=golive_pyrowave_adapter");
    println!("cargo:rustc-link-lib=dylib=pyrowave-metal");
    println!("cargo:rustc-link-lib=c++");
    for framework in ["Metal", "Foundation", "IOSurface"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
}

fn run(command: &mut Command, action: &str) {
    let status = command
        .status()
        .unwrap_or_else(|e| panic!("could not {action}: {e}"));
    if !status.success() {
        panic!("failed to {action} ({status})");
    }
}
