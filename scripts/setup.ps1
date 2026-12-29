#!/usr/bin/env pwsh
# setup.ps1 - ValenceBox Rust product: one command to build/refresh the
# binaries + staged artifacts and make `vb` available on PATH (Windows).
#
# This is the Windows counterpart of scripts/setup.sh (C-19a). Product
# doctrine (docs/rewrite/oracle-freeze-build-decoupling.md): the product is
# engine-rs + the vb CLI + the staged assets under stage/. sandbox/ is the
# frozen TS oracle - this script never builds or touches it.
#
# Why not scripts\setup.sh under Git Bash/WSL? Git Bash misreports the
# platform, build-qemu.sh refuses win32, and WSL builds Linux ELF binaries
# the Windows engine cannot run. This script uses the native flows only:
# build-qemu.ps1 (MSYS2 UCRT64) for QEMU and build-guest.sh (docker) for
# the guest images.
#
# Usage:
#   pwsh scripts\setup.ps1             # full setup/update (interactive: asks
#                                      #   before long artifact builds)
#   pwsh scripts\setup.ps1 -Yes        # same, no prompts (CI-friendly)
#   pwsh scripts\setup.ps1 -Fast       # skip both builds; assume binaries +
#                                      #   staged artifacts are current
#   pwsh scripts\setup.ps1 -Install    # full setup + a vb.cmd stub in
#                                      #   %USERPROFILE%\.local\bin
#   pwsh scripts\setup.ps1 -Help
#
# Re-runs are cheap: each phase is a no-op when already current. This script
# is the "update" path - run it again after pulling to refresh.
#
# Prerequisites: cargo (rustup), Docker Desktop, MSYS2 (winget install
# MSYS2.MSYS2), and a bash for build-guest.sh (Git for Windows, or MSYS2
# with the openssh package). Missing any of them is a phase-0 exit 2.
#
# Exit codes: 0 ok, 1 error, 2 missing prerequisite.

[CmdletBinding()]
param(
    [switch]$Yes,         # no prompts (CI-friendly)
    [switch]$Fast,        # skip the rust + artifact builds
    [switch]$SkipBuilds,  # alias of -Fast (setup.sh --skip-builds parity)
    [switch]$Install,     # also drop a vb.cmd stub in %USERPROFILE%\.local\bin
    [switch]$Help
)

$ErrorActionPreference = "Stop"

if ($Help) {
    @'
setup.ps1 - ValenceBox Rust product setup (Windows counterpart of scripts/setup.sh).

Usage:
  pwsh scripts\setup.ps1             full setup/update (interactive: asks
                                     before long artifact builds)
  pwsh scripts\setup.ps1 -Yes        same, no prompts (CI-friendly)
  pwsh scripts\setup.ps1 -Fast       skip both builds; assume binaries +
                                     staged artifacts are current
  pwsh scripts\setup.ps1 -Install    full setup + a vb.cmd stub in
                                     %USERPROFILE%\.local\bin
  pwsh scripts\setup.ps1 -Help       this text

Re-runs are cheap: each phase is a no-op when already current. This script
is the "update" path - run it again after pulling to refresh.

Product doctrine: the product is engine-rs + the vb CLI + the staged assets
under stage/. sandbox/ is the frozen TS oracle - never built or touched.

Exit codes: 0 ok, 1 error, 2 missing prerequisite.
'@ | Write-Host
    exit 0
}
if ($SkipBuilds) { $Fast = $true }

function Write-Say([string]$msg) { Write-Host "setup: $msg" }
function Fail([string]$msg, [int]$code = 1) {
    Write-Host "setup: ERROR: $msg"
    exit $code
}

# Windows-only by design (C-19a): the native counterpart of scripts/setup.sh.
# Running it under WSL/pwsh-on-Linux would follow the Git-Bash/WSL mistake it
# exists to avoid, so bail out early with the right pointer.
if ($env:OS -ne "Windows_NT") {
    Fail "setup.ps1 is Windows-only - on Linux/macOS run: bash scripts/setup.sh" 1
}

$scriptDir = $PSScriptRoot
$repoRoot = Split-Path -Parent $PSScriptRoot

$VbRelease = Join-Path $repoRoot "engine-rs\target\release\vb-bin.exe"
$VbDebug = Join-Path $repoRoot "engine-rs\target\debug\vb-bin.exe"
# M16 (C-19a/H-37 residual): the product needs BOTH binaries — a vb-bin-only
# tree must not pass Test-NeedsRustBuild as "current" (vb start then dies on
# the missing worker), mirroring setup.sh's VB_WORKER_RELEASE check.
$VbWorkerRelease = Join-Path $repoRoot "engine-rs\target\release\vb-workerd.exe"

# ---- phase 0: prerequisites ---------------------------------------------------
$missing = @()

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $missing += "cargo (install Rust via https://rustup.rs)"
}

$script:MsysRoot = $null
$script:BashExe = $null

if (-not $Fast) {
    if (-not (Get-Command docker -ErrorAction SilentlyContinue)) {
        $missing += "docker (Docker Desktop)"
    }

    # MSYS2 - the UCRT64 toolchain host for build-qemu.ps1. Same discovery
    # as build-qemu.ps1 itself ($env:MSYS2_ROOT, then the standard spots),
    # but validated here so a bad MSYS2_ROOT fails at preflight, not an
    # hour into the QEMU build.
    $msysRoot = $env:MSYS2_ROOT
    if ($msysRoot -and -not (Test-Path -LiteralPath (Join-Path $msysRoot "usr\bin\bash.exe"))) {
        Write-Say "MSYS2_ROOT points at $msysRoot but usr\bin\bash.exe is missing there - ignoring"
        $msysRoot = $null
    }
    if (-not $msysRoot) {
        $candidates = @("C:\msys64", "C:\msys64-ucrt")
        if ($env:ProgramFiles) { $candidates += (Join-Path $env:ProgramFiles "msys64") }
        $msysRoot = $candidates | Where-Object { Test-Path -LiteralPath (Join-Path $_ "usr\bin\bash.exe") } | Select-Object -First 1
    }
    $script:MsysRoot = $msysRoot
    if (-not $msysRoot) {
        $missing += "MSYS2 (winget install MSYS2.MSYS2) - build-qemu.ps1 needs it"
    }

    # bash for build-guest.sh (the docker pipeline script). Prefer Git Bash
    # (it ships ssh-keygen, which build-guest.sh needs), then MSYS2's bash,
    # then a bash on PATH that is NOT the System32 WSL stub (WSL would build
    # Linux ELF binaries - exactly what this native flow avoids).
    $bashCandidates = @()
    $gitCmd = Get-Command git -ErrorAction SilentlyContinue
    if ($gitCmd) {
        $gitDir = Split-Path -Parent (Split-Path -Parent $gitCmd.Source)
        $bashCandidates += (Join-Path $gitDir "bin\bash.exe")
        $bashCandidates += (Join-Path $gitDir "usr\bin\bash.exe")
    }
    if ($env:ProgramFiles) { $bashCandidates += (Join-Path $env:ProgramFiles "Git\bin\bash.exe") }
    if (${env:ProgramFiles(x86)}) { $bashCandidates += (Join-Path ${env:ProgramFiles(x86)} "Git\bin\bash.exe") }
    if ($script:MsysRoot) { $bashCandidates += (Join-Path $script:MsysRoot "usr\bin\bash.exe") }
    $pathBash = Get-Command bash -ErrorAction SilentlyContinue
    if ($pathBash -and $pathBash.Source -notlike "*\System32\*") { $bashCandidates += $pathBash.Source }

    foreach ($c in $bashCandidates) {
        if (-not (Test-Path -LiteralPath $c)) { continue }
        # Probe the host-side tools build-guest.sh actually needs. ssh-keygen
        # is the one that varies: Git Bash ships it, a bare MSYS2 does not.
        & $c -c 'for t in uname sed awk ssh-keygen; do command -v "$t" >/dev/null 2>&1 || exit 1; done' 2>$null
        if ($LASTEXITCODE -eq 0) { $script:BashExe = $c; break }
    }
    if (-not $script:BashExe) {
        $missing += "bash for scripts\build-guest.sh (Git for Windows, or MSYS2 with the openssh package)"
    }
}

if ($missing.Count -gt 0) {
    Fail ("missing prerequisites: " + ($missing -join "; ") + " (install then re-run)") 2
}

# ---- phase 1: Rust binaries (the "update" core) --------------------------------
function Test-NeedsRustBuild {
    # Stale iff any source under engine-rs is newer than the release vb-bin.
    # Mirrors setup.sh (H-37): *.rs + the workspace manifests
    # (Cargo.toml/Cargo.lock - a dependency change must trigger a rebuild);
    # engine-rs\target is pruned, build outputs are never inputs.
    $engineRs = Join-Path $repoRoot "engine-rs"
    if (-not (Test-Path -LiteralPath $VbRelease)) { return $true }
    # M16: both release binaries must exist (C-19a/H-37 residual) — a tree
    # with vb-bin.exe but no vb-workerd.exe is not "current".
    if (-not (Test-Path -LiteralPath $VbWorkerRelease)) { return $true }
    if (-not (Test-Path -LiteralPath $engineRs)) { return $true }
    $binTime = (Get-Item -LiteralPath $VbRelease).LastWriteTime
    $pending = New-Object System.Collections.Generic.Stack[string]
    $pending.Push($engineRs)
    while ($pending.Count -gt 0) {
        $dir = $pending.Pop()
        foreach ($sub in [System.IO.Directory]::EnumerateDirectories($dir)) {
            $leaf = [System.IO.Path]::GetFileName($sub)
            if ($leaf -ne "target" -and $leaf -ne ".git") { $pending.Push($sub) }
        }
        foreach ($file in [System.IO.Directory]::EnumerateFiles($dir)) {
            $leaf = [System.IO.Path]::GetFileName($file)
            $isSource = ($leaf -like "*.rs") -or ($leaf -eq "Cargo.toml") -or ($leaf -eq "Cargo.lock")
            if (-not $isSource) { continue }
            $fi = New-Object System.IO.FileInfo $file
            if ($fi.LastWriteTime -gt $binTime) { return $true }
        }
    }
    return $false
}

if (-not $Fast -and (Test-NeedsRustBuild)) {
    Write-Say "building release binaries (cargo build --release)..."
    Push-Location (Join-Path $repoRoot "engine-rs")
    try {
        cargo build --release
        $cargoExit = $LASTEXITCODE
    } finally {
        Pop-Location
    }
    if ($cargoExit -ne 0) { Fail "cargo build failed (exit $cargoExit)" }
} else {
    if (Test-Path -LiteralPath $VbRelease) { Write-Say "rust binaries: current" }
    else { Write-Say "rust binaries: missing (--fast)" }
}

if (-not (Test-Path -LiteralPath $VbRelease)) {
    if (Test-Path -LiteralPath $VbDebug) {
        # M16: setup.sh parity — the debug binary is a valid fallback even
        # under -Fast (the vb.cmd launcher resolves release -> debug the same
        # way), so only fail when NEITHER exists.
        Write-Say "rust binaries: release missing - debug binary will be used (target\debug)"
    } elseif ($Fast) {
        Fail "no built binary (target\release|debug\vb-bin.exe) and -Fast skips the build - run without -Fast"
    } else {
        Write-Say "sanity: no engine binary found - check the cargo build output above"
    }
}

# ---- phase 2: staged artifacts (QEMU + guest images) ----------------------------
function Test-NeedsArtifacts {
    # QEMU binary + guest kernel/rootfs + the debug key (build-guest.sh
    # generates it). Image names carry the -arm64 suffix for arm64 hosts
    # (build-guest.sh defaults --arch to the HOST arch) - mirrors setup.sh.
    $qemuExe = Join-Path $repoRoot "stage\resources\qemu\win32\qemu-system-x86_64.exe"
    if (-not (Test-Path -LiteralPath $qemuExe)) { return $true }
    $imgSuffix = ""
    if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { $imgSuffix = "-arm64" }
    $images = Join-Path $repoRoot "stage\images"
    if (-not (Test-Path -LiteralPath (Join-Path $images "root$imgSuffix.qcow2"))) { return $true }
    if (-not (Test-Path -LiteralPath (Join-Path $images "vmlinuz$imgSuffix.bin"))) { return $true }
    if (-not (Test-Path -LiteralPath (Join-Path $images "vm-debug"))) { return $true }
    return $false
}

function Build-Artifacts {
    Write-Say "building QEMU (win32) and guest images - this is the long step (~8 GB disk, network)..."
    # QEMU: run build-qemu.ps1 in a CHILD pwsh process. It sets
    # Set-StrictMode -Version 3 and $env:MSYSTEM=UCRT64, which must not leak
    # into this session (dot-sourcing would).
    $pwshExe = (Get-Process -Id $PID).Path
    if (-not $pwshExe) { $pwshExe = (Get-Command pwsh -ErrorAction SilentlyContinue).Source }
    if (-not $pwshExe) { Fail "cannot locate a PowerShell executable to run build-qemu.ps1" }
    & $pwshExe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $scriptDir "build-qemu.ps1")
    if ($LASTEXITCODE -ne 0) { Fail "build-qemu.ps1 failed (exit $LASTEXITCODE)" }
    # Guest images: build-guest.sh (docker pipeline) under bash. Run it from
    # the scripts dir so its own `cd "$(dirname "$0")/.."` lands on the repo
    # root regardless of Windows/POSIX path-mapping quirks.
    Push-Location $scriptDir
    try {
        & $script:BashExe "build-guest.sh"
        $guestExit = $LASTEXITCODE
    } finally {
        Pop-Location
    }
    if ($guestExit -ne 0) { Fail "build-guest.sh failed (exit $guestExit)" }
}

if (-not $Fast -and (Test-NeedsArtifacts)) {
    if ($Yes) {
        Build-Artifacts
    } else {
        $reply = Read-Host "setup: staged artifacts are missing; build QEMU + guest images now? [y/N]"
        if ($reply -match '^\s*[yY]') { Build-Artifacts }
        else { Write-Say "artifacts NOT built - vb will fail at start until you run this without -Fast" }
    }
} else {
    if (Test-NeedsArtifacts) { Write-Say "staged artifacts: missing (--fast)" }
    else { Write-Say "staged artifacts: already built" }
}

# ---- phase 3: launcher + session wiring -----------------------------------------
# setup-shell.ps1 is the single source of truth for the stage\bin\vb.cmd
# template: it writes the launcher, exports VALENCEBOX_* for THIS session and
# prepends stage\bin to PATH. Dot-sourcing keeps one implementation.
. (Join-Path $scriptDir "setup-shell.ps1")
Write-Say "launcher installed: $repoRoot\stage\bin\vb.cmd"

# ---- phase 4: PATH visibility (-Install) ----------------------------------------
if ($Install) {
    $binDir = Join-Path $env:USERPROFILE ".local\bin"
    New-Item -ItemType Directory -Force -Path $binDir | Out-Null
    $link = Join-Path $binDir "vb.cmd"
    $target = Join-Path $repoRoot "stage\bin\vb.cmd"
    if (Test-Path -LiteralPath $link) {
        try { Remove-Item -LiteralPath $link -Force -ErrorAction Stop } catch { }
    }
    # A stub that calls the real launcher, NOT a symlink: cmd.exe does not
    # resolve symlinks for %~dp0, so a symlinked vb.cmd would see the link's
    # directory and compute the wrong repo root. The stub hardcodes this
    # install's absolute path; if the repo moves, re-run to refresh it.
    # (A plain COPY of vb.cmd would break the same %~dp0 math.)
    # M16: wrapped in setlocal/endlocal exactly like the setup-shell.ps1
    # launcher — otherwise the stub's `set "VB=..."` persists in the CALLER's
    # cmd session (and clobbers any pre-existing VB var). RC is captured
    # before endlocal so the engine exit code survives.
    @"
@echo off
setlocal EnableExtensions
set "VB=$target"
if not exist "%VB%" (
    echo vb: launcher missing at %VB% - repo moved? re-run: pwsh scripts\setup.ps1 -Install >&2
    endlocal & exit /b 1
)
call "%VB%" %*
set "RC=%errorlevel%"
endlocal & exit /b %RC%
"@ | Set-Content -Path $link -Encoding ASCII
    Write-Say "wrote launcher stub $link (make sure that dir is on your PATH)"
    if ($env:PATH -notlike "*$binDir*") {
        Write-Say "note: $binDir is not on your PATH yet"
    }
}

# ---- done -------------------------------------------------------------------------
Write-Say "done - this session is wired (stage\bin on PATH, VALENCEBOX_* set)."
Write-Say "new shells: run  . $scriptDir\setup-shell.ps1  (session-only),"
Write-Say "  or add once to PATH: $repoRoot\stage\bin"
if (-not $Install) { Write-Say "  (or rerun: pwsh scripts\setup.ps1 -Install)" }
Write-Say "then: vb ls"
exit 0