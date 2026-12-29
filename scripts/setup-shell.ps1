# setup-shell.ps1 - ValenceBox session hook for PowerShell (Windows).
#
# Run in a dev shell to get VALENCEBOX_* exports + stage\bin on PATH for THIS
# session only. Build/refresh binaries + staged artifacts first with the
# native Windows flow:
#
#   pwsh scripts\setup.ps1        # full setup: builds, launcher, session
#   . .\scripts\setup-shell.ps1   # session-only wiring (no build)
#
# Git Bash / WSL are NOT supported build paths (Git Bash misreports the
# platform, WSL builds Linux ELFs) - C-19a. This hook writes the
# stage\bin\vb.cmd launcher (idempotent) and exports the session defaults.
# scripts\setup.ps1 dot-sources this file, so it must stay dot-source
# compatible: no param block, no exit.
#
# Product doctrine: never builds sandbox/ (the frozen TS oracle).

$ErrorActionPreference = "Stop"

# Resolve the repo root from this script's own path.
$Root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path

$StageBin = Join-Path $Root "stage\bin"
$StageResources = Join-Path $Root "stage\resources"
$StageImages = Join-Path $Root "stage\images"

# Environment defaults: respect pre-existing VALENCEBOX_* overrides.
if (-not $env:VALENCEBOX_RESOURCES_ROOT) { $env:VALENCEBOX_RESOURCES_ROOT = $StageResources }
if (-not $env:VALENCEBOX_IMAGES_ROOT)    { $env:VALENCEBOX_IMAGES_ROOT = $StageImages }
if ($env:PATH -notlike "*$StageBin*")    { $env:PATH = "$StageBin;$env:PATH" }

# Idempotent launcher for cmd.exe / anything that calls `vb` (M-35):
# - setlocal: batch `set` persists in the CALLER's cmd session otherwise,
#   leaking VALENCEBOX_* and friends into every shell the launcher ran in.
# - release -> debug fallback mirrors setup.sh's VB_RELEASE/VB_DEBUG logic
#   (the old template hard-failed with "not built" whenever only a debug
#   binary existed).
# - RC is captured before endlocal so the engine exit code survives.
# - ASCII-only: written via Set-Content -Encoding ASCII.
$Launcher = Join-Path $StageBin "vb.cmd"
$LauncherDir = Split-Path $Launcher -Parent
if (-not (Test-Path $LauncherDir)) { New-Item -ItemType Directory -Path $LauncherDir -Force | Out-Null }
@"
@echo off
setlocal EnableExtensions
rem vb - ValenceBox CLI launcher (managed by scripts/setup.ps1 / setup-shell.ps1)
set "ROOT=%~dp0..\.."
if not defined VALENCEBOX_RESOURCES_ROOT set "VALENCEBOX_RESOURCES_ROOT=%ROOT%\stage\resources"
if not defined VALENCEBOX_IMAGES_ROOT set "VALENCEBOX_IMAGES_ROOT=%ROOT%\stage\images"
set "VB=%ROOT%\engine-rs\target\release\vb-bin.exe"
if not exist "%VB%" set "VB=%ROOT%\engine-rs\target\debug\vb-bin.exe"
if not exist "%VB%" (
    echo vb: engine-rs binary not built - run: pwsh scripts\setup.ps1 >&2
    endlocal & exit /b 1
)
"%VB%" %*
set "RC=%errorlevel%"
endlocal & exit /b %RC%
"@ | Set-Content -Path $Launcher -Encoding ASCII

Write-Host "setup-shell: vb ready (root $Root) - try: vb ls"