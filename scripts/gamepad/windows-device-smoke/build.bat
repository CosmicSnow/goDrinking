@echo off
REM GoLive Play Together — build the Windows-local LVH smoke harness.
REM
REM Runs ONLY on a local Windows/x64 MSVC console. Takes NO guessed paths,
REM performs NO downloads/installs, touches NO driver/broker/registry.
REM All link inputs are explicit caller-provided directories; the shim
REM static library itself is built independently by the caller per
REM platform-windows/src/gamepad_lvh/README.md (pinned SDK
REM v2026.914.1218.10, commit 53e1a949fc0784af716b782ddfa6c647cafd1f05).
REM
REM Usage (from an "x64 Native Tools Command Prompt"):
REM   build.bat <LANE_INCLUDE_DIR> <SHIM_LIB_DIR> [OUT_DIR]
REM     LANE_INCLUDE_DIR  directory containing lvh_gamepad_abi.h
REM                        (repo: platform-windows\src\gamepad_lvh)
REM     SHIM_LIB_DIR      directory containing caller-built
REM                        golive_lvh_gamepad_shim.lib (same toolchain/x64)
REM     OUT_DIR            optional output dir (default: .\out)
REM Produces OUT_DIR\device_smoke.exe and OUT_DIR\visibility_check.exe.
setlocal EnableDelayedExpansion

if /I not "%VSCMD_ARG_TGT_ARCH%"=="x64" (
  echo REFUSED: run from an "x64 Native Tools Command Prompt" ^(VSCMD_ARG_TGT_ARCH=%VSCMD_ARG_TGT_ARCH%^).
  exit /b 2
)
where cl >nul 2>&1
if errorlevel 1 (
  echo REFUSED: cl.exe not found; run from an x64 Native Tools prompt.
  exit /b 2
)
if "%~1"=="" goto :usage
if "%~2"=="" goto :usage
set "LANE_INC=%~1"
set "SHIM_LIB=%~2"
set "OUT_DIR=%~3"
if "%OUT_DIR%"=="" set "OUT_DIR=%~dp0out"
if not exist "%LANE_INC%\lvh_gamepad_abi.h" (
  echo REFUSED: lvh_gamepad_abi.h not found under "%LANE_INC%".
  exit /b 2
)
if not exist "%SHIM_LIB%\golive_lvh_gamepad_shim.lib" (
  echo REFUSED: golive_lvh_gamepad_shim.lib not found under "%SHIM_LIB%".
  echo   Build it independently first per platform-windows\src\gamepad_lvh\README.md.
  exit /b 2
)
if not exist "%OUT_DIR%" mkdir "%OUT_DIR%" || (
  echo REFUSED: cannot create "%OUT_DIR%".
  exit /b 2
)
set "HERE=%~dp0"

cl /nologo /EHsc /std:c++17 /W4 /WX /DWIN32_LEAN_AND_MEAN ^
  /I"%LANE_INC%" ^
  "%HERE%device_smoke.cpp" ^
  "%SHIM_LIB%\golive_lvh_gamepad_shim.lib" ^
  /link /OUT:"%OUT_DIR%\device_smoke.exe" /MACHINE:X64
if errorlevel 1 (
  echo BUILD-FAIL device_smoke.
  exit /b 3
)
cl /nologo /EHsc /std:c++17 /W4 /WX /DWIN32_LEAN_AND_MEAN ^
  "%HERE%visibility_check.cpp" xinput.lib ^
  /link /OUT:"%OUT_DIR%\visibility_check.exe" /MACHINE:X64
if errorlevel 1 (
  echo BUILD-FAIL visibility_check.
  exit /b 3
)
echo BUILD-OK "%OUT_DIR%\device_smoke.exe" "%OUT_DIR%\visibility_check.exe"
exit /b 0

:usage
echo usage: build.bat ^<LANE_INCLUDE_DIR^> ^<SHIM_LIB_DIR^> [OUT_DIR]
exit /b 2
