#!/usr/bin/env pwsh
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string] $SourceRoot,

    [string] $OutputParent = (Join-Path $env:TEMP "golive-pyrowave-windows")
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$PyroWaveCommit = "a32b05e03d70826b19d4d11ff74fe166ed74371b"
$GraniteCommit = "53090429539bf3404250d18fe58db971f0907c04"
$Submodules = @(
    "third_party/volk",
    "third_party/khronos/vulkan-headers"
)

function Invoke-Checked([string] $Program, [string[]] $Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Program $($Arguments -join ' ') failed with exit code $LASTEXITCODE"
    }
}

function Get-CheckedOutput([string] $Program, [string[]] $Arguments) {
    $output = & $Program @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Program $($Arguments -join ' ') failed with exit code $LASTEXITCODE"
    }
    return ($output | Out-String).Trim()
}

if ($env:OS -ne "Windows_NT") {
    throw "This smoke command requires native Windows; it does not cross-compile."
}

$source = (Resolve-Path -LiteralPath $SourceRoot).Path
$granite = Join-Path $source "Granite"
if (-not (Test-Path -LiteralPath (Join-Path $source "CMakeLists.txt") -PathType Leaf)) {
    throw "SourceRoot must be the pre-existing PyroWave checkout."
}
if (-not (Test-Path -LiteralPath (Join-Path $granite "CMakeLists.txt") -PathType Leaf)) {
    throw "Missing Granite checkout at SourceRoot/Granite; prepare pinned dependencies before running."
}

$pyroHead = Get-CheckedOutput "git" @("-C", $source, "rev-parse", "HEAD")
if ($pyroHead -ne $PyroWaveCommit) {
    throw "PyroWave HEAD is $pyroHead; expected pinned commit $PyroWaveCommit."
}
$graniteHead = Get-CheckedOutput "git" @("-C", $granite, "rev-parse", "HEAD")
if ($graniteHead -ne $GraniteCommit) {
    throw "Granite HEAD is $graniteHead; expected pinned commit $GraniteCommit."
}

# The outer checkout may see Granite as an untracked sibling because the
# upstream checkout_granite.sh clones it there. That is the only accepted
# outer-tree dirt; all tracked PyroWave changes and all other untracked files
# fail. Granite and its pinned submodules must themselves be completely clean.
$outerStatus = Get-CheckedOutput "git" @("-C", $source, "status", "--porcelain", "--untracked-files=all")
$unexpectedOuterStatus = @($outerStatus -split "`r?`n" | Where-Object {
    $_ -and -not ($_ -match '^\?\? Granite(/|$)')
})
if ($unexpectedOuterStatus.Count -gt 0) {
    throw "PyroWave source checkout is not clean:`n$($unexpectedOuterStatus -join "`n")"
}

$graniteStatus = Get-CheckedOutput "git" @("-C", $granite, "status", "--porcelain", "--untracked-files=all")
if ($graniteStatus) {
    throw "Granite checkout must be clean:`n$graniteStatus"
}

foreach ($submodule in $Submodules) {
    $path = Join-Path $granite ($submodule -replace '/', [IO.Path]::DirectorySeparatorChar)
    $entry = Get-CheckedOutput "git" @("-C", $granite, "ls-tree", "HEAD", "--", $submodule)
    if ($entry -notmatch '^160000 commit ([0-9a-f]{40})\s+') {
        throw "Granite does not pin $submodule as a gitlink."
    }
    $expected = $Matches[1]
    if (-not (Test-Path -LiteralPath (Join-Path $path ".git"))) {
        throw "Pinned dependency is not initialized: Granite/$submodule"
    }
    $actual = Get-CheckedOutput "git" @("-C", $path, "rev-parse", "HEAD")
    if ($actual -ne $expected) {
        throw "Granite/$submodule is at $actual; Granite pins $expected."
    }
    $status = Get-CheckedOutput "git" @("-C", $path, "status", "--porcelain", "--untracked-files=all")
    if ($status) {
        throw "Pinned dependency must be clean: Granite/$submodule`n$status"
    }
}

$cmakeText = Get-CheckedOutput "cmake" @("--version")
if ($cmakeText -notmatch 'cmake version (\d+)\.(\d+)\.(\d+)') {
    throw "Could not determine CMake version."
}
$cmakeVersion = [version]::new([int]$Matches[1], [int]$Matches[2], [int]$Matches[3])
if ($cmakeVersion -lt [version]"3.27.0") {
    throw "PyroWave's Windows CMake path requires CMake 3.27+; found $cmakeVersion."
}

$vswhereCandidates = @(
    (Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio/Installer/vswhere.exe"),
    (Join-Path $env:ProgramFiles "Microsoft Visual Studio/Installer/vswhere.exe")
) | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) }
if ($vswhereCandidates.Count -eq 0) {
    throw "Visual Studio Installer/vswhere.exe not found; an x64 MSVC toolchain is required."
}
$vs = Get-CheckedOutput $vswhereCandidates[0] @("-latest", "-products", "*", "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64", "-property", "installationPath")
if (-not $vs) {
    throw "No Visual Studio installation with the x64 C++ toolchain was found."
}

New-Item -ItemType Directory -Force -Path $OutputParent | Out-Null
$outputParentPath = (Resolve-Path -LiteralPath $OutputParent).Path
$build = Join-Path $outputParentPath ("smoke-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $build | Out-Null

Write-Host "Pinned PyroWave: $pyroHead"
Write-Host "Pinned Granite:  $graniteHead"
Write-Host "Fresh build:     $build"

# Standard top-level C API path. Do not enable PYROWAVE_DEVEL/UTILS, build
# interop/capture tools, or silently turn a missing Vulkan SDK into a skip.
Invoke-Checked "cmake" @(
    "-S", $source,
    "-B", $build,
    "-G", "Visual Studio 17 2022",
    "-A", "x64",
    "-DCMAKE_BUILD_TYPE=Release",
    "-DPYROWAVE_DEVEL=OFF",
    "-DPYROWAVE_UTILS=OFF"
)
Invoke-Checked "cmake" @(
    "--build", $build,
    "--config", "Release",
    "--target", "pyrowave-device-validation", "pyrowave-c-test",
    "--parallel"
)

$deviceValidation = Get-ChildItem -LiteralPath $build -Filter "pyrowave-device-validation.exe" -File -Recurse |
    Select-Object -First 1
$cApiTest = Get-ChildItem -LiteralPath $build -Filter "pyrowave-c-test.exe" -File -Recurse |
    Select-Object -First 1
if (-not $deviceValidation) {
    throw "Expected pyrowave-device-validation.exe was not produced."
}
if (-not $cApiTest) {
    throw "Expected pyrowave-c-test.exe was not produced."
}

Push-Location $deviceValidation.DirectoryName
try {
    Invoke-Checked $deviceValidation.FullName @("--roundtrip", "--timeout", "60")
    Invoke-Checked $cApiTest.FullName @()
}
finally {
    Pop-Location
}

Write-Host "PyroWave Windows x64 device validation and C API tests passed."
Write-Host "Build products and logs remain under: $build"
