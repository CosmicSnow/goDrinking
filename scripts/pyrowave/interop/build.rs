use std::env;
use std::path::{Path, PathBuf};

const UPSTREAM_COMMIT: &str = "a32b05e03d70826b19d4d11ff74fe166ed74371b";

fn main() {
    println!("cargo:rerun-if-env-changed=PYROWAVE_WINDOWS_SOURCE");
    println!("cargo:rerun-if-env-changed=PYROWAVE_WINDOWS_LIB_DIR");
    println!("cargo:rerun-if-env-changed=PYROWAVE_WINDOWS_DLL");
    println!("cargo:rerun-if-env-changed=VULKAN_SDK");

    let windows = env::var_os("CARGO_FEATURE_WINDOWS_BACKEND").is_some();
    let macos = env::var_os("CARGO_FEATURE_MACOS_BACKEND").is_some();
    if windows && macos {
        panic!("select exactly one fixture CLI backend feature");
    }
    if !windows {
        return;
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
        || env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("x86_64")
    {
        panic!("windows-backend is supported only on Windows x64 MSVC");
    }

    let source = required_path("PYROWAVE_WINDOWS_SOURCE");
    let lib_dir = required_path("PYROWAVE_WINDOWS_LIB_DIR");
    let dll = required_file("PYROWAVE_WINDOWS_DLL");
    let sdk = required_path("VULKAN_SDK");
    let bridge =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../platform-windows/src/pyrowave");
    let upstream_head = git_output(&source, &["rev-parse", "HEAD"]);
    if upstream_head != UPSTREAM_COMMIT {
        panic!("trusted PyroWave source must be pinned to {UPSTREAM_COMMIT}");
    }
    let upstream_header = source.join("pyrowave.h");
    let vk_include = sdk.join("Include").join("vulkan");
    let import_lib = lib_dir.join("libpyrowave-shared.lib");
    for (path, label) in [
        (bridge.join("bridge.cpp"), "existing Windows bridge.cpp"),
        (bridge.join("abi.h"), "existing Windows abi.h"),
        (upstream_header, "pinned PyroWave pyrowave.h"),
        (
            vk_include.join("vulkan.h"),
            "Vulkan SDK Include/vulkan/vulkan.h",
        ),
        (import_lib, "staged PyroWave import library"),
    ] {
        if !path.is_file() {
            panic!("missing {label}: {}", path.display());
        }
    }
    if dll.file_name().and_then(|name| name.to_str()) != Some("libpyrowave-shared-1.dll") {
        panic!("PYROWAVE_WINDOWS_DLL must explicitly name the matching libpyrowave-shared-1.dll");
    }
    if dll.parent() != Some(lib_dir.as_path()) {
        panic!("PYROWAVE_WINDOWS_DLL and libpyrowave-shared.lib must be staged from the same explicit build directory");
    }
    println!("cargo:rerun-if-changed={}", dll.display());

    println!(
        "cargo:rerun-if-changed={}",
        bridge.join("bridge.cpp").display()
    );
    println!("cargo:rerun-if-changed={}", bridge.join("abi.h").display());
    println!(
        "cargo:rerun-if-changed={}",
        source.join("pyrowave.h").display()
    );
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=libpyrowave-shared");

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .warnings(true)
        .file(bridge.join("bridge.cpp"))
        .include(&bridge)
        .include(&source)
        .include(sdk.join("Include"));
    build.compile("golive_pyrowave_windows_bridge");
}

fn required_path(name: &str) -> PathBuf {
    let value =
        env::var_os(name).unwrap_or_else(|| panic!("set {name} to an explicitly trusted path"));
    let path = PathBuf::from(value);
    if !path.is_dir() {
        panic!("{name} must name an existing directory: {}", path.display());
    }
    path.canonicalize()
        .unwrap_or_else(|error| panic!("cannot resolve {name}: {error}"))
}

fn required_file(name: &str) -> PathBuf {
    let value =
        env::var_os(name).unwrap_or_else(|| panic!("set {name} to an explicitly trusted file"));
    let path = PathBuf::from(value);
    if !path.is_file() {
        panic!("{name} must name an existing file: {}", path.display());
    }
    path.canonicalize()
        .unwrap_or_else(|error| panic!("cannot resolve {name}: {error}"))
}

fn git_output(repo: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("cannot run git for pinned source check: {error}"));
    if !output.status.success() {
        panic!("git source revision check failed");
    }
    String::from_utf8(output.stdout)
        .expect("git revision must be UTF-8")
        .trim()
        .to_owned()
}
