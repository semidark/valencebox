#!/usr/bin/env pwsh
# Build QEMU natively on Windows using the MSYS2 MinGW-w64 toolchain.
#
# This is the Windows counterpart of build-qemu.sh: same pinned source version
# (scripts/qemu.version), same sha256 pins (scripts/qemu.sha256), same
# MANIFEST.json provenance output. ValenceBox never falls back to a
# system-installed QEMU — this build is the only QEMU the app will use.
#
# Prerequisites: MSYS2 (https://www.msys2.org) and PowerShell 7 (pwsh).
# If MSYS2 is not found, install with:
#   winget install MSYS2.MSYS2
#
# Output: sandbox/resources/qemu/win32/
#   qemu-system-x86_64.exe, qemu-img.exe, required DLLs, pc-bios/, MANIFEST.json
#
# Builds are cached in build/qemu/ at repo root (delete to force a clean build).

Set-StrictMode -Version 3
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$scriptDir = $PSScriptRoot
$repoRoot = Split-Path -Parent $PSScriptRoot
$buildDir = Join-Path $repoRoot "build\qemu"
$outDir = Join-Path $repoRoot "sandbox\resources\qemu\win32"
$pcbiosDir = Join-Path $outDir "pc-bios"

$version = (Get-Content (Join-Path $scriptDir "qemu.version") -Raw).Trim()
if (-not $version) { throw "scripts/qemu.version is empty" }
$tarball = "qemu-$version.tar.xz"
$shaFile = Join-Path $scriptDir "qemu.sha256"
$targetList = "x86_64-softmmu"
$jobs = if ($env:JOBS) { $env:JOBS } else { $env:NUMBER_OF_PROCESSORS }

function Get-PinnedHash([string]$name) {
    $line = Get-Content $shaFile |
        Where-Object { $_ -match '^[0-9a-f]{64}\s+' + [regex]::Escape($name) + '\s*$' } |
        Select-Object -First 1
    if (-not $line) { throw "no sha256 pinned for $name in scripts/qemu.sha256" }
    return ($line -split '\s+')[0]
}

function Verify-Sha256([string]$path, [string]$name) {
    $expected = Get-PinnedHash $name
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $path).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        Remove-Item -LiteralPath $path -Force
        throw "sha256 mismatch for $name`n  expected: $expected`n  actual:   $actual"
    }
    Write-Output "==> sha256 verified: $name"
}

# ── Locate MSYS2 ──
$msysRoot = $env:MSYS2_ROOT
if (-not $msysRoot) {
    $candidates = @("C:\msys64", "C:\msys64-ucrt", (Join-Path ${env:ProgramFiles} "msys64"))
    $msysRoot = $candidates | Where-Object { Test-Path (Join-Path $_ "usr\bin\bash.exe") } | Select-Object -First 1
}
if (-not $msysRoot) {
    Write-Error @"
MSYS2 not found (checked C:\msys64 and `$env:MSYS2_ROOT).
Install it first — this script builds QEMU natively, it does not download one:
    winget install MSYS2.MSYS2
Then re-run this script.
"@
    exit 1
}
$bash = Join-Path $msysRoot "usr\bin\bash.exe"
Write-Output "==> using MSYS2 at $msysRoot"

function Invoke-Msys([string]$script, [string]$label) {
    Write-Output "==> $label"
    & $bash -lc $script
    if ($LASTEXITCODE -ne 0) { throw "MSYS step failed (exit $LASTEXITCODE): $label" }
}

# ── Fetch + verify source (same pins as build-qemu.sh) ──
New-Item -ItemType Directory -Force $buildDir | Out-Null
$tarballPath = Join-Path $buildDir $tarball
if (-not (Test-Path $tarballPath)) {
    Write-Output "==> fetching QEMU $version"
    Invoke-WebRequest -Uri "https://download.qemu.org/$tarball" -OutFile $tarballPath -UseBasicParsing
}
Verify-Sha256 $tarballPath $tarball

# ── Toolchain packages ──
# Sync databases/core first: a fresh winget-installed MSYS2 (or one that has
# not been updated in a while) has stale/absent package databases and pacman
# -S would fail with "target not found". Each Invoke-Msys is a fresh bash
# process, so a core update that asks for a shell restart is satisfied
# naturally between the two calls.
Invoke-Msys "pacman -Syu --noconfirm --needed" "refreshing MSYS2 package databases"
$packages = @(
    "make",
    "mingw-w64-x86_64-gcc",
    "mingw-w64-x86_64-pkgconf",
    "mingw-w64-x86_64-meson",
    "mingw-w64-x86_64-ninja",
    "mingw-w64-x86_64-python",
    "mingw-w64-x86_64-glib2",
    "mingw-w64-x86_64-pixman",
    "mingw-w64-x86_64-zlib",
    "mingw-w64-x86_64-zstd",
    "mingw-w64-x86_64-slirp"
)
Invoke-Msys ("pacman -S --needed --noconfirm " + ($packages -join " ")) "installing build dependencies via pacman"

# ── Configure + build inside MSYS (MinGW-w64 environment) ──
# Windows paths cross into bash as env vars and are converted with cygpath,
# so the here-string stays free of PowerShell interpolation.
$env:VB_BUILD_DIR = $buildDir
$env:VB_TARBALL = $tarball
$env:VB_VERSION = $version
$env:VB_TARGETS = $targetList
$env:VB_JOBS = "$jobs"
$env:VB_OUT_DIR = $outDir

Invoke-Msys @'
set -euo pipefail
export PATH=/mingw64/bin:/usr/bin:/bin
cd "$(cygpath -u "$VB_BUILD_DIR")"
if [ ! -d "qemu-$VB_VERSION" ]; then
    echo "==> extracting"
    tar -xf "$VB_TARBALL"
fi
cd "qemu-$VB_VERSION"
rm -rf build
mkdir build
cd build
../configure \
    --target-list="$VB_TARGETS" \
    --enable-whpx \
    --enable-slirp \
    --enable-zstd \
    --disable-docs \
    --disable-gcrypt \
    --disable-gnutls \
    --disable-nettle \
    --disable-werror
make -j"$VB_JOBS"
make -j"$VB_JOBS" qemu-img
'@ "configuring and building QEMU $version (whpx, slirp, zstd)"

# ── Stage binaries + runtime DLLs + firmware ──
if (Test-Path $outDir) {
    $stale = @(Get-ChildItem $outDir -Exclude ".gitkeep")
    if ($stale.Count -gt 0) { Remove-Item -Recurse -Force $stale }
}
New-Item -ItemType Directory -Force $outDir, $pcbiosDir | Out-Null

Invoke-Msys @'
set -euo pipefail
export PATH=/mingw64/bin:/usr/bin:/bin
src="$(cygpath -u "$VB_BUILD_DIR")/qemu-$VB_VERSION"
out="$(cygpath -u "$VB_OUT_DIR")"
cd "$src/build"
cp qemu-system-x86_64.exe qemu-img.exe "$out/"
# Copy every MinGW DLL the binaries resolve at runtime (ldd follows the
# same loader search order the exe will use).
for exe in qemu-system-x86_64.exe qemu-img.exe; do
    ldd "$exe" | awk '/\/mingw64\// {print $3}' | while read -r dll; do
        [ -f "$dll" ] && cp -n "$dll" "$out/"
    done
done
for f in bios-256k.bin bios-microvm.bin vgabios-stdvga.bin \
         linuxboot_dma.bin efi-virtio.rom kvmvapic.bin; do
    [ -f "$src/pc-bios/$f" ] && cp "$src/pc-bios/$f" "$out/pc-bios/"
done
echo "  staged: $(ls "$out"/*.exe | xargs -n1 basename | tr '\n' ' ')"
echo "  dlls:   $(ls "$out"/*.dll | wc -l)"
echo "  firmware: $(ls "$out/pc-bios" | wc -l) files"
'@ "staging binaries, DLLs and firmware"

# ── Provenance manifest (same schema as build-qemu.sh) ──
$binaries = [ordered]@{}
foreach ($name in @("qemu-system-x86_64.exe", "qemu-img.exe")) {
    $p = Join-Path $outDir $name
    if (Test-Path $p) { $binaries[$name] = (Get-FileHash -Algorithm SHA256 -LiteralPath $p).Hash.ToLowerInvariant() }
}
$manifest = [ordered]@{
    qemuVersion  = $version
    tarballSha256 = (Get-PinnedHash $tarball)
    targetList   = $targetList
    builtAt      = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
    binaries     = $binaries
}
$manifestPath = Join-Path $outDir "MANIFEST.json"
# .NET WriteAllText writes UTF-8 without BOM on every PowerShell version;
# Set-Content -Encoding utf8 would add a BOM under powershell.exe 5.1, which
# JSON.parse in qemuManifest() rejects.
[IO.File]::WriteAllText($manifestPath, ($manifest | ConvertTo-Json -Depth 3))
Write-Output "==> $manifestPath"
Write-Output "==> win32 build done"
