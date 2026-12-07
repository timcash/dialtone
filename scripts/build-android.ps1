<#
.SYNOPSIS
Cross-compile dialtone for Android aarch64 (aarch64-linux-android) using the Android NDK.

.DESCRIPTION
Reads the Android NDK path from $env:ANDROID_NDK_HOME, $env:ANDROID_NDK_ROOT, or the
newest version under $env:ANDROID_HOME\ndk (or $env:ANDROID_SDK_ROOT\ndk).
Sets CARGO_PROFILE_*_PANIC=unwind because iroh's Android netdev/n0-dns-resolver crates
probe ndk_context inside std::panic::catch_unwind for standalone CLI binaries without a JVM.

.EXAMPLE
$env:ANDROID_NDK_HOME = "C:\path\to\android\ndk\27.3.13750724"
.\scripts\build-android.ps1 -Profile release -ApiLevel 34
#>
[CmdletBinding()]
param(
    [ValidateSet("release", "dist")]
    [string]$Profile = "release",
    [int]$ApiLevel = $(if ($env:ANDROID_API_LEVEL) { [int]$env:ANDROID_API_LEVEL } else { 34 }),
    [string]$NdkHome = $env:ANDROID_NDK_HOME
)

$ErrorActionPreference = "Stop"

if (-not $NdkHome) { $NdkHome = $env:ANDROID_NDK_ROOT }
if (-not $NdkHome) {
    $sdkRoot = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { $env:ANDROID_SDK_ROOT }
    if ($sdkRoot -and (Test-Path (Join-Path $sdkRoot "ndk"))) {
        $latest = Get-ChildItem (Join-Path $sdkRoot "ndk") -Directory | Sort-Object Name -Descending | Select-Object -First 1
        if ($latest) { $NdkHome = $latest.FullName }
    }
}

if (-not $NdkHome -or -not (Test-Path $NdkHome)) {
    throw "Android NDK not found. Set ANDROID_NDK_HOME (or ANDROID_NDK_ROOT / ANDROID_HOME) and retry."
}

$toolchainBin = Join-Path $NdkHome "toolchains\llvm\prebuilt\windows-x86_64\bin"
$clang = Join-Path $toolchainBin "aarch64-linux-android$ApiLevel-clang.cmd"
$ar = Join-Path $toolchainBin "llvm-ar.exe"

if (-not (Test-Path $clang)) {
    throw "NDK clang wrapper not found at: $clang (try adjusting -ApiLevel, e.g. 29..34)"
}
if (-not (Test-Path $ar)) {
    throw "NDK llvm-ar not found at: $ar"
}

$env:CC_aarch64_linux_android = $clang
$env:AR_aarch64_linux_android = $ar
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = $clang
# Required so netdev and n0-dns-resolver can catch_unwind missing ndk_context in standalone CLI mode.
$env:CARGO_PROFILE_RELEASE_PANIC = "unwind"
$env:CARGO_PROFILE_DIST_PANIC = "unwind"

$cargoArgs = @("build", "--target", "aarch64-linux-android")
if ($Profile -eq "release") {
    $cargoArgs += "--release"
} else {
    $cargoArgs += @("--profile", $Profile)
}

Write-Host "Building dialtone (target=aarch64-linux-android, profile=$Profile, api=$ApiLevel)"
Write-Host "  NDK:    $NdkHome"
Write-Host "  Linker: $clang"

& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "target" }
$outBin = Join-Path $targetDir "aarch64-linux-android\$Profile\dialtone"
if (Test-Path $outBin) {
    $size = (Get-Item $outBin).Length
    Write-Host "Built: $outBin ($size bytes)"
}
