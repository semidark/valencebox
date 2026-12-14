#!/usr/bin/env pwsh
# Build QEMU natively on Windows using the MSYS2 UCRT64 toolchain
# (mingw-w64-ucrt-x86_64-*; libslirp is only published for ucrt64).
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
    # .gitattributes forces CRLF on *.ps1 in Windows checkouts, and here-
    # strings preserve those literal \r bytes — MSYS2 bash would choke
    # ("set: pipefail\r: invalid option name"). Normalize to LF before
    # handing the script to bash.
    & $bash -lc $script.Replace("`r`n", "`n")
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

# ── Toolchain packages (UCRT64 environment) ──
# UCRT64, not MSVCRT mingw64: libslirp is only published for ucrt64/clang
# environments (mingw-w64-x86_64-libslirp does not exist), and MSYS2's own
# mingw-w64-qemu package targets ucrt64. The toolchain env must match the
# library env (MSVCRT and UCRT runtimes do not mix).
$env:MSYSTEM = "UCRT64"
# Sync twice (per https://www.msys2.org/docs/ci/): when -Syu upgrades core
# packages (msys2-runtime/pacman/bash) it upgrades ONLY those and exits,
# leaving the rest outdated; the second pass completes the upgrade. Each
# Invoke-Msys is a fresh bash process, satisfying the "restart the shell"
# requirement between passes.
Invoke-Msys "pacman --noconfirm --needed -Syuu" "refreshing MSYS2 package databases (pass 1/2)"
Invoke-Msys "pacman --noconfirm --needed -Syuu" "completing MSYS2 core upgrade (pass 2/2)"
$packages = @(
    "make",
    # git: the release tarball does not bundle the dtc (libfdt) subproject —
    # Linux builds use system libfdt; here meson must fetch dtc via its
    # pinned wrap-git (needed for microvm device trees). MSYS2 has no UCRT64
    # dtc package (only msys/dtc, built against msys-2.0.dll — not linkable
    # into a bundleable UCRT64 qemu).
    "git",
    # diffutils: meson requires the `diff` program for the qapi-schema tests;
    # Linux build containers ship diffutils by default, MSYS2 does not.
    "diffutils",
    "mingw-w64-ucrt-x86_64-gcc",
    "mingw-w64-ucrt-x86_64-pkgconf",
    "mingw-w64-ucrt-x86_64-meson",
    "mingw-w64-ucrt-x86_64-ninja",
    "mingw-w64-ucrt-x86_64-python",
    "mingw-w64-ucrt-x86_64-glib2",
    "mingw-w64-ucrt-x86_64-pixman",
    "mingw-w64-ucrt-x86_64-zlib",
    "mingw-w64-ucrt-x86_64-zstd",
    "mingw-w64-ucrt-x86_64-libslirp"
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
export PATH=/ucrt64/bin:/usr/bin:/bin
cd "$(cygpath -u "$VB_BUILD_DIR")"
if [ ! -f "qemu-$VB_VERSION/configure" ]; then
    echo "==> extracting"
    # The tarball contains dangling symlinks (e.g. roms/edk2 X11IncludeHack
    # -> /opt/X11/include). Without native-symlink support MSYS2 tar emulates
    # them by copying and exits non-zero on dangling ones. Extract into a
    # temp dir tolerating that status, verify the tree, then move it into
    # place — a half-extracted tree must not persist as qemu-$VB_VERSION/.
    rm -rf "qemu-$VB_VERSION.tmp"
    mkdir "qemu-$VB_VERSION.tmp"
    tar -xf "$VB_TARBALL" -C "qemu-$VB_VERSION.tmp" || true
    if [ ! -f "qemu-$VB_VERSION.tmp/qemu-$VB_VERSION/configure" ]; then
        echo "ERROR: extraction incomplete (configure missing after tar)" >&2
        rm -rf "qemu-$VB_VERSION.tmp"
        exit 1
    fi
    rm -rf "qemu-$VB_VERSION"
    mv "qemu-$VB_VERSION.tmp/qemu-$VB_VERSION" .
    rmdir "qemu-$VB_VERSION.tmp"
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
export PATH=/ucrt64/bin:/usr/bin:/bin
src="$(cygpath -u "$VB_BUILD_DIR")/qemu-$VB_VERSION"
out="$(cygpath -u "$VB_OUT_DIR")"
cd "$src/build"
cp qemu-system-x86_64.exe qemu-img.exe "$out/"
# Copy every UCRT64 DLL the binaries resolve at runtime (ldd follows the
# same loader search order the exe will use). Plain if-block: `cp -n` warns
# (coreutils 9.3+) or fails (9.2) on existing files, and a trailing
# `[ -f ... ] && cp` would make the piped while-subshell exit 1 under
# set -o pipefail when the last ldd line names a missing file.
for exe in qemu-system-x86_64.exe qemu-img.exe; do
    ldd "$exe" | awk '/\/ucrt64\// {print $3}' | while read -r dll; do
        if [ -f "$dll" ] && [ ! -e "$out/$(basename "$dll")" ]; then
            cp "$dll" "$out/"
        fi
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
