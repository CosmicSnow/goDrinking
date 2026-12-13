#!/usr/bin/env pwsh
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string] $SourceRoot,

    [Parameter(Mandatory = $true)]
    [string] $BuildRoot,

    [Parameter(Mandatory = $true)]
    [string] $PyroWaveDll,

    [Parameter(Mandatory = $true)]
    [string] $PyroWaveImportLibrary,

    [Parameter(Mandatory = $true)]
    [string] $VulkanSdkRoot,

    [string] $OutputParent = (Join-Path $env:TEMP "golive-pyrowave-adapter")
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
$PinnedPyroWave = "a32b05e03d70826b19d4d11ff74fe166ed74371b"

function Resolve-File([string] $Path, [string] $Label) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "$Label is missing: $Path"
    }
    return (Resolve-Path -LiteralPath $Path).Path
}

function Resolve-Directory([string] $Path, [string] $Label) {
    if (-not (Test-Path -LiteralPath $Path -PathType Container)) {
        throw "$Label is missing: $Path"
    }
    return (Resolve-Path -LiteralPath $Path).Path
}

function Assert-Under([string] $Path, [string] $Root, [string] $Label) {
    $prefix = $Root.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    if (-not $Path.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "$Label must be under the verified build directory: $Path"
    }
}

if ($env:OS -ne "Windows_NT") {
    throw "Adapter roundtrip requires native Windows; no cross-build or driver emulation."
}

$source = Resolve-Directory $SourceRoot "PyroWave source"
$build = Resolve-Directory $BuildRoot "existing native smoke build"
$dll = Resolve-File $PyroWaveDll "PyroWave DLL"
$importLib = Resolve-File $PyroWaveImportLibrary "PyroWave import library"
$sdk = Resolve-Directory $VulkanSdkRoot "Vulkan SDK"
$head = (& git -C $source rev-parse HEAD | Out-String).Trim()
if ($LASTEXITCODE -ne 0 -or $head -ne $PinnedPyroWave) {
    throw "PyroWave source must be pinned at $PinnedPyroWave; got '$head'."
}
$header = Join-Path $source "pyrowave.h"
if (-not (Test-Path -LiteralPath $header -PathType Leaf)) {
    throw "Pinned checkout lacks pyrowave.h."
}
Assert-Under $dll $build "PyroWave DLL"
Assert-Under $importLib $build "PyroWave import library"

$sdkInclude = Resolve-Directory (Join-Path $sdk "Include") "Vulkan SDK Include"
$vulkanHeader = Join-Path $sdkInclude "vulkan/vulkan.h"
if (-not (Test-Path -LiteralPath $vulkanHeader -PathType Leaf)) {
    throw "Vulkan SDK Include lacks vulkan/vulkan.h."
}
$sdkBin = Resolve-Directory (Join-Path $sdk "Bin") "Vulkan SDK Bin"
$vulkanLoader = Resolve-File (Join-Path $sdkBin "vulkan-1.dll") "Vulkan loader"

$repo = (Resolve-Path (Join-Path $PSScriptRoot "../../..")).Path
$adapterRoot = Join-Path $repo "platform-windows/src/pyrowave"
$abi = Resolve-File (Join-Path $adapterRoot "abi.h") "adapter ABI header"
$bridge = Resolve-File (Join-Path $adapterRoot "bridge.cpp") "adapter bridge source"
$cmakeSource = Resolve-Directory (Join-Path $PSScriptRoot "adapter-smoke") "adapter smoke source"
$main = Resolve-File (Join-Path $cmakeSource "main.cpp") "adapter smoke caller"

New-Item -ItemType Directory -Force -Path $OutputParent | Out-Null
$outputParentPath = (Resolve-Path -LiteralPath $OutputParent).Path
$stage = Join-Path $outputParentPath ("run-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $stage | Out-Null
$stage = (Resolve-Path -LiteralPath $stage).Path

$cmakeBuild = Join-Path $stage "cmake"
$cmakeArgs = @(
    "-S", $cmakeSource,
    "-B", $cmakeBuild,
    "-G", "Visual Studio 17 2022",
    "-A", "x64",
    "-DPYROWAVE_SOURCE=$source",
    "-DVULKAN_INCLUDE=$sdkInclude",
    "-DPYROWAVE_IMPORT_LIB=$importLib",
    "-DBRIDGE_SOURCE=$bridge",
    "-DABI_INCLUDE=$adapterRoot",
    "-DSMOKE_SOURCE=$main",
    "-DSTAGE_DIR=$stage"
)
& cmake @cmakeArgs
if ($LASTEXITCODE -ne 0) { throw "Adapter CMake configure failed: $LASTEXITCODE" }
& cmake --build $cmakeBuild --config Release --parallel
if ($LASTEXITCODE -ne 0) { throw "Adapter C++ build failed: $LASTEXITCODE" }

$runDir = Join-Path $stage "Release"
$exe = Resolve-File (Join-Path $runDir "golive-pyrowave-adapter-smoke.exe") "adapter smoke executable"
Copy-Item -LiteralPath $dll -Destination (Join-Path $runDir (Split-Path $dll -Leaf))
Copy-Item -LiteralPath $vulkanLoader -Destination (Join-Path $runDir "vulkan-1.dll")

# Keep dependency search explicit and minimal: adjacent staged DLLs plus the
# Windows system directory. No inherited PATH entries or arbitrary DLL search.
$system32 = Join-Path $env:SystemRoot "System32"
$oldPath = $env:PATH
try {
    $env:PATH = "$runDir;$system32"
    Push-Location $runDir
    try {
        & $exe
        if ($LASTEXITCODE -ne 0) {
            throw "Adapter native roundtrip failed with exit code $LASTEXITCODE."
        }
    }
    finally {
        Pop-Location
    }
}
finally {
    $env:PATH = $oldPath
}

Write-Host "Adapter ABI native roundtrip passed. Staged evidence: $stage"
