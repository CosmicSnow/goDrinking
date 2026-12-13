#!/usr/bin/env python3
"""Static contract test for the Windows gamepad LVH lane.

Verifies, without building anything, touching the network, or loading any
driver, that the lane files honor their contracts:

- lvh_gamepad_abi.h exposes exactly the expected C API (functions, status
  values, slot cap, input layout).
- lvh_gamepad_map.h maps all 17 core buttons to the verified upstream
  ordinals and never touches misc/touchpad/paddle bits.
- lvh_gamepad_shim.cpp references only MIT public SDK headers plus its own
  lane headers and the C++ standard library (no SAL broker/driver paths,
  no license API calls, no LoadLibrary).
- canonical mod.rs declares the ABI and uses raw c_int at every foreign
  status boundary (no Rust enum crosses FFI).
- Core contract still says BUTTON_COUNT == 17 (mapping table width).
- The lane README cites the pinned release and the license map.

Usage: python3 scripts/gamepad/windows_vhid_contract_test.py
Exit code 0 + "CONTRACT-OK" on success.
"""

import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
LANE = REPO / "platform-windows" / "src" / "gamepad_lvh"
CORE_GAMEPAD = REPO / "core" / "src" / "gamepad.rs"

failures = []


def check(cond, name):
    print(("ok: " if cond else "FAIL: ") + name)
    if not cond:
        failures.append(name)


def read(name):
    return (LANE / name).read_text()


def main():
    abi = read("lvh_gamepad_abi.h")
    expected_fns = [
        "lvh_gp_status_name",
        "lvh_gp_probe_available",
        "lvh_gp_runtime_create",
        "lvh_gp_runtime_destroy",
        "lvh_gp_slot_create_xbox_series",
        "lvh_gp_slot_submit",
        "lvh_gp_slot_submit_neutral",
        "lvh_gp_slot_close",
        "lvh_gp_slot_destroy",
    ]
    for fn in expected_fns:
        check(re.search(r"\b" + fn + r"\s*\(", abi) is not None,
              f"abi declares {fn}")
    for status, value in [("LVH_GP_OK", 0), ("LVH_GP_INVALID_ARG", 1),
                          ("LVH_GP_UNAVAILABLE", 2), ("LVH_GP_NOT_LICENSED", 3),
                          ("LVH_GP_DENIED", 4), ("LVH_GP_CLOSED", 5),
                          ("LVH_GP_BACKEND_FAILURE", 6), ("LVH_GP_UNSUPPORTED", 7)]:
        check(re.search(rf"{status}\s*=\s*{value}\b", abi) is not None,
              f"abi status {status}={value}")
    check("LVH_GP_MAX_SLOTS" in abi, "abi declares slot cap")

    mapping = read("lvh_gamepad_map.h")
    table = re.search(r"kButtonToBit\[17\] = \{([^}]*)\}", mapping, re.S)
    check(table is not None, "map has 17-entry button table")
    if table:
        entries = [re.sub(r"//.*", "", e).strip() for e in table.group(1).split(",")]
        entries = [e for e in entries if e]
        check(len(entries) == 17, "map table has exactly 17 entries")
        nums = [int(e) for e in entries]
        check(sorted(n for n in nums if n >= 0) ==
              [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
              "map covers upstream ordinals 0..14 exactly once (no misc/touchpad/paddle)")
        check(nums.count(-1) == 2, "map folds exactly LT/RT (indexes 6,7)")
        check(all(n < 15 or n == -1 for n in nums),
              "map never emits misc1/touchpad/paddle ordinals (>=15)")
    core = CORE_GAMEPAD.read_text()
    m = re.search(r"pub const BUTTON_COUNT:\s*u32\s*=\s*(\d+);", core)
    check(m is not None and int(m.group(1)) == 17,
          "core BUTTON_COUNT is still 17 (mapping width)")

    shim = read("lvh_gamepad_shim.cpp")
    shim_code = re.sub(r"//.*", "", shim)  # boundary talk lives in comments
    for inc in re.findall(r'#include\s*[<"]([^">]+)[">]', shim_code):
        allowed = (
            inc.startswith("lvh_gamepad_")
            or inc.startswith("libvirtualhid/")
            or inc in ("cstddef", "cstdint", "memory", "new",
                       "utility", "vector")
        )
        check(allowed, f"shim include allowed: {inc}")
    for banned in ["broker", "driver/", "windows_license", "LoadLibrary",
                   "license.hpp", "LicenseRef", "MSI", "msi",
                   "license::", "LicenseState", "validate_license",
                   "install", "Install", "registry", "Registry"]:
        check(banned not in shim_code, f"shim has no {banned!r} contact")
    # "activation" is only acceptable as the upstream status enumerator
    # activation_limit_reached (mapped to NOT_LICENSED, message dropped).
    for m in re.finditer(r"activation", shim_code):
        context = shim_code[max(0, m.start() - 0):m.end() + 14]
        check(context == "activation_limit_reached",
              "shim touches activation only via activation_limit_reached")
    check("xbox_series" in shim, "shim creates only the Xbox Series profile")
    for other in ["xbox_360", "xbox_one", "create_keyboard", "create_mouse",
                  "create_touchscreen", "create_trackpad", "create_pen_tablet"]:
        check(other not in shim, f"shim exposes no {other}")

    ffi = read("mod.rs")
    for fn in expected_fns[1:]:  # status_name is intentionally not needed by Rust
        check(fn in ffi, f"canonical Rust module declares {fn}")
    check('#[link(name = "golive_lvh_gamepad_shim", kind = "static")]' in ffi,
          "native wrapper links explicit static shim")
    for signature in [
        "fn lvh_gp_probe_available(out_available: *mut c_int) -> c_int;",
        "fn lvh_gp_runtime_create() -> *mut AbiRuntime;",
        "fn lvh_gp_runtime_destroy(runtime: *mut AbiRuntime);",
        "fn lvh_gp_slot_create_xbox_series(",
        "out_status: *mut c_int",
        ") -> *mut AbiSlot;",
        "fn lvh_gp_slot_submit(slot: *mut AbiSlot, input: *const AbiInput) -> c_int;",
        "fn lvh_gp_slot_submit_neutral(slot: *mut AbiSlot) -> c_int;",
        "fn lvh_gp_slot_close(slot: *mut AbiSlot) -> c_int;",
        "fn lvh_gp_slot_destroy(slot: *mut AbiSlot);",
    ]:
        check(signature in ffi, f"raw integer ABI signature: {signature}")
    check("#[repr(i32)]" not in ffi,
          "no Rust enum is used for a foreign status")
    check("#[cfg(windows)]\nmod native" in ffi,
          "real native symbols are Windows-only")
    check(not (LANE / "lvh_gamepad_ffi.rs").exists(),
          "redundant unwired ABI mirror is absent")
    check("fn status_from_abi(code: i32)" in ffi and
          "_ => Err(Status::BackendFailure)" in ffi,
          "unknown native status maps to backend failure")
    check("fn null_create_result(code: i32)" in ffi,
          "null creation result is handled explicitly")

    readme = read("README.md")
    readme_low = readme.lower()
    for needle in ["v2026.914.1218.10", "license-map.md",
                   "source-available", "mit public sdk",
                   "src/platform/windows/driver/",
                   "src/platform/windows/broker/"]:
        check(needle in readme_low, f"readme cites {needle}")

    if failures:
        print(f"{len(failures)} CONTRACT FAILURES")
        return 1
    print("CONTRACT-OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
