<#
.SYNOPSIS
    Quick launcher for Freefall Windows (ultra-low-latency fork).
.EXAMPLE
    .\scripts\run-windows.ps1 -Command doctor
    .\scripts\run-windows.ps1 -Command brain -Provider gemini:gemini-4-hydrogen
    .\scripts\run-windows.ps1 -Command client -Mode dry-run -Text "scroll down"
    .\scripts\run-windows.ps1 -Command client -Mode background -Private notepad -Text "type hello"
    .\scripts\run-windows.ps1 -Command client -Mode drive -AllowDrive -Text "open notepad"
    .\scripts\run-windows.ps1 -Command snap -Out frame.jpg
    .\scripts\run-windows.ps1 -Command mcp
#>
param(
    [ValidateSet("brain", "client", "mcp", "doctor", "windows", "elements", "snap", "build")]
    [string]$Command = "doctor",
    [string]$Provider = "",
    [ValidateSet("dry-run", "background", "drive")]
    [string]$Mode = "dry-run",
    [switch]$AllowDrive,
    [string]$Private = "",
    [string]$Text = "",
    [string]$Out = "frame.jpg",
    [int]$FrameIntervalMs = 100,
    [ValidateSet("system", "off")]
    [string]$Tts = "off",
    [switch]$Fake
)

$ErrorActionPreference = 'Stop'
$RepoRoot = Split-Path -Parent $PSScriptRoot
$VenvPy = Join-Path $RepoRoot ".venv\Scripts\python.exe"
$FreefallExe = Join-Path $RepoRoot ".venv\Scripts\freefall.exe"
$ConfigPath = Join-Path $RepoRoot "freefall.windows.toml"
$env:CARGO_TARGET_DIR = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "C:\ft" }
$DistBin = Join-Path $RepoRoot "dist\freefall-windows.exe"
$ReleaseBin = Join-Path $env:CARGO_TARGET_DIR "release\freefall-windows.exe"
$DebugBin = Join-Path $env:CARGO_TARGET_DIR "debug\freefall-windows.exe"

function Get-ClientBin {
    if (Test-Path $DistBin) { return $DistBin }
    if (Test-Path $ReleaseBin) { return $ReleaseBin }
    if (Test-Path $DebugBin) { return $DebugBin }
    Write-Host "Building freefall-windows.exe (release)..." -ForegroundColor Cyan
    & cargo build --locked --release --manifest-path (Join-Path $RepoRoot "clients\Cargo.toml") -p freefall-windows
    if ($LASTEXITCODE -ne 0) { throw "Build failed" }
    New-Item -ItemType Directory -Force -Path (Split-Path $DistBin) | Out-Null
    Copy-Item -Force $ReleaseBin $DistBin
    return $DistBin
}

switch ($Command) {
    "build" {
        & cargo build --locked --release --manifest-path (Join-Path $RepoRoot "clients\Cargo.toml") -p freefall-windows
        if ($LASTEXITCODE -ne 0) { throw "Build failed" }
        New-Item -ItemType Directory -Force -Path (Split-Path $DistBin) | Out-Null
        Copy-Item -Force $ReleaseBin $DistBin
        Write-Host "Built: $DistBin" -ForegroundColor Green
    }
    "doctor" {
        & $FreefallExe doctor --config $ConfigPath
    }
    "brain" {
        $argsList = @("serve", "--config", $ConfigPath)
        if ($Provider) { $argsList += @("--provider", $Provider) }
        & $FreefallExe @argsList
    }
    "mcp" {
        $env:FREEFALL_CONFIG = $ConfigPath
        if ($Provider) { $env:FREEFALL_PROVIDER = $Provider }
        & $FreefallExe mcp
    }
    "windows" {
        $bin = Get-ClientBin
        & $bin windows
    }
    "elements" {
        $bin = Get-ClientBin
        if (-not $Private) { throw "Pass -Private <app or pid> for elements" }
        & $bin elements $Private
    }
    "snap" {
        $bin = Get-ClientBin
        if ($Private) {
            & $bin snap --private $Private --out $Out
        } else {
            & $bin snap --screen --out $Out
        }
    }
    "client" {
        $bin = Get-ClientBin
        $argsList = @("--mode", $Mode, "--frame-interval-ms", "$FrameIntervalMs", "--tts", $Tts)
        if ($Fake) { $argsList += "--fake" }
        if ($AllowDrive) { $argsList += "--allow-drive" }
        if ($Private) { $argsList += @("--private", $Private) }
        if ($Text) { $argsList += @("--text", $Text) }
        & $bin @argsList
    }
}
