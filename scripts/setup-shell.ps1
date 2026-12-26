# setup-shell.ps1 — ValenceBox session hook for PowerShell (Windows).
#
# Run in a dev shell to get VALENCEBOX_* exports + stage\bin on PATH for THIS
# session only. Run `bash scripts/setup.sh` (git-bash/WSL) or the PS1 build
# flow first to build/refresh binaries + staged artifacts; this hook just
# wires the shell to them. It also installs the stage\bin\vb.cmd launcher.
#
#   . .\scripts\setup-shell.ps1
#
# Product doctrine: never builds sandbox/ (the frozen TS oracle).

$ErrorActionPreference = "Stop"

# Resolve the repo root from this script's own path.
$Root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path

$StageBin = Join-Path $Root "stage\bin"
$StageResources = Join-Path $Root "stage\resources"
$StageImages = Join-Path $Root "stage\images"

if (-not (Test-Path (Join-Path $StageBin "vb.cmd"))) {
    Write-Host "setup-shell: launcher not found at $StageBin\vb.cmd — run scripts\setup.sh first (git-bash/WSL)" -ForegroundColor Yellow
}

# Environment defaults: respect pre-existing VALENCEBOX_* overrides.
if (-not $env:VALENCEBOX_RESOURCES_ROOT) { $env:VALENCEBOX_RESOURCES_ROOT = $StageResources }
if (-not $env:VALENCEBOX_IMAGES_ROOT)    { $env:VALENCEBOX_IMAGES_ROOT = $StageImages }
if ($env:PATH -notlike "*$StageBin*")    { $env:PATH = "$StageBin;$env:PATH" }

# Idempotent launcher for cmd.exe / anything that calls `vb`:
$Launcher = Join-Path $StageBin "vb.cmd"
$LauncherDir = Split-Path $Launcher -Parent
if (-not (Test-Path $LauncherDir)) { New-Item -ItemType Directory -Path $LauncherDir -Force | Out-Null }
@"
@echo off
rem vb — ValenceBox CLI launcher (managed by scripts/setup.sh / setup-shell.ps1)
set ROOT=%~dp0..\..
if defined VALENCEBOX_RESOURCES_ROOT goto :skipres
set "VALENCEBOX_RESOURCES_ROOT=%ROOT%\stage\resources"
:skipres
if defined VALENCEBOX_IMAGES_ROOT goto :skipimg
set "VALENCEBOX_IMAGES_ROOT=%ROOT%\stage\images"
:skipimg
"%ROOT%\engine-rs\target\release\vb-bin.exe" %*
if errorlevel 9009 goto :notbuilt
exit /b %errorlevel%
:notbuilt
echo vb: engine-rs release binary not built — run scripts\setup.sh (git-bash/WSL) >&2
exit /b 1
"@ | Set-Content -Path $Launcher -Encoding ASCII

Write-Host "setup-shell: vb ready (root $Root) — try: vb ls"
