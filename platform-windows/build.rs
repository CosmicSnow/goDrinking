use std::{env, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=LVH_GAMEPAD_LVH_LIB_DIR");
    println!("cargo:rerun-if-env-changed=LVH_GAMEPAD_LVH_INCLUDE_DIR");
    println!("cargo:rerun-if-changed=src/gamepad_lvh/lvh_gamepad_abi.h");
    for name in [
        "PYROWAVE_WINDOWS_SOURCE",
        "PYROWAVE_WINDOWS_VULKAN_INCLUDE_DIR",
        "PYROWAVE_WINDOWS_LIB",
        "PYROWAVE_WINDOWS_DLL",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if env::var_os("CARGO_FEATURE_GAMEPAD_LVH_EXPERIMENTAL").is_some() && target_os == "windows" {
        build_gamepad();
    }
    if env::var_os("CARGO_FEATURE_PYROWAVE_EXPERIMENTAL").is_some() {
        if target_os != "windows"
            || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
            || env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("x86_64")
        {
            panic!("pyrowave-experimental supports only Windows x64 MSVC");
        }
        build_pyrowave();
    }
}

fn build_gamepad() {
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        panic!("gamepad-lvh-experimental supports only an explicitly provisioned MSVC build");
    }
    let lib_dir = env::var_os("LVH_GAMEPAD_LVH_LIB_DIR")
        .map(PathBuf::from)
        .expect("set LVH_GAMEPAD_LVH_LIB_DIR to the directory containing caller-built golive_lvh_gamepad_shim.lib");
    let include_dir = env::var_os("LVH_GAMEPAD_LVH_INCLUDE_DIR")
        .map(PathBuf::from)
        .expect("set LVH_GAMEPAD_LVH_INCLUDE_DIR to pinned libvirtualhid v2026.914.1218.10 public headers");
    for header in [
        include_dir.join("libvirtualhid/libvirtualhid.hpp"),
        include_dir.join("libvirtualhid/profiles.hpp"),
    ] {
        if !header.is_file() {
            panic!(
                "required pinned public SDK header is missing: {}",
                header.display()
            );
        }
    }
    let library = lib_dir.join("golive_lvh_gamepad_shim.lib");
    if !library.is_file() {
        panic!(
            "caller-built shim library is missing: {}",
            library.display()
        );
    }
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=golive_lvh_gamepad_shim");
}

fn build_pyrowave() {
    let source = required_path("PYROWAVE_WINDOWS_SOURCE");
    let vulkan_include = required_path("PYROWAVE_WINDOWS_VULKAN_INCLUDE_DIR");
    let library = required_file("PYROWAVE_WINDOWS_LIB");
    let dll = required_file("PYROWAVE_WINDOWS_DLL");
    let bridge = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/pyrowave");
    const PIN: &str = "a32b05e03d70826b19d4d11ff74fe166ed74371b";
    if git_output(&source, &["rev-parse", "HEAD"]) != PIN {
        panic!("trusted PyroWave source must be pinned to {PIN}");
    }
    let expected_lib = "libpyrowave-shared.lib";
    let expected_dll = "libpyrowave-shared-1.dll";
    for (path, label) in [
        (bridge.join("bridge.cpp"), "repository bridge.cpp"),
        (bridge.join("abi.h"), "repository ABI header"),
        (source.join("pyrowave.h"), "pinned PyroWave header"),
        (
            vulkan_include.join("vulkan/vulkan.h"),
            "selected Vulkan vulkan.h",
        ),
    ] {
        if !path.is_file() {
            panic!("missing {label}: {}", path.display());
        }
    }
    if library.file_name().and_then(|n| n.to_str()) != Some(expected_lib) {
        panic!("PYROWAVE_WINDOWS_LIB must explicitly name the matching {expected_lib}");
    }
    if dll.file_name().and_then(|n| n.to_str()) != Some(expected_dll) {
        panic!("PYROWAVE_WINDOWS_DLL must explicitly name the matching {expected_dll}");
    }
    if library.parent() != dll.parent() {
        panic!("PyroWave import library and DLL must be staged in the same explicit directory");
    }
    for path in [&library, &dll] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!(
        "cargo:rerun-if-changed={}",
        bridge.join("bridge.cpp").display()
    );
    println!("cargo:rerun-if-changed={}", bridge.join("abi.h").display());
    println!(
        "cargo:rerun-if-changed={}",
        source.join("pyrowave.h").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        vulkan_include.join("vulkan/vulkan.h").display()
    );
    println!(
        "cargo:rustc-link-search=native={}",
        library.parent().unwrap().display()
    );
    println!("cargo:rustc-link-lib=dylib=libpyrowave-shared");

    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .warnings(true)
        .file(bridge.join("bridge.cpp"))
        .include(&bridge)
        .include(&source)
        .include(&vulkan_include)
        .compile("golive_pyrowave_windows_bridge");
}

fn required_path(name: &str) -> PathBuf {
    let path =
        env::var_os(name).unwrap_or_else(|| panic!("set {name} to an explicitly trusted path"));
    let path = PathBuf::from(path);
    if !path.is_dir() {
        panic!("{name} must name an existing directory: {}", path.display());
    }
    path.canonicalize()
        .unwrap_or_else(|e| panic!("cannot resolve {name}: {e}"))
}

fn required_file(name: &str) -> PathBuf {
    let path =
        env::var_os(name).unwrap_or_else(|| panic!("set {name} to an explicitly trusted file"));
    let path = PathBuf::from(path);
    if !path.is_file() {
        panic!("{name} must name an existing file: {}", path.display());
    }
    path.canonicalize()
        .unwrap_or_else(|e| panic!("cannot resolve {name}: {e}"))
}

fn git_output(repo: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("cannot run git for pinned source check: {e}"));
    if !output.status.success() {
        panic!("git source revision check failed");
    }
    String::from_utf8(output.stdout)
        .expect("git revision must be UTF-8")
        .trim()
        .to_owned()
}
