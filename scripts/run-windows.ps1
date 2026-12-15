<#
.SYNOPSIS
    Launcher completo do Freefall Windows (voz estilo Skydive, daemon MCP e utilitários).
.EXAMPLE
    .\scripts\run-windows.ps1 -Command voice -AllowDrive
    .\scripts\run-windows.ps1 -Command voice -Mode guide
    .\scripts\run-windows.ps1 -Command voice -Mode dry-run
    .\scripts\run-windows.ps1 -Command voice -AllowDrive -Tts system
    .\scripts\run-windows.ps1 -Command daemon -Mode drive -AllowDrive
    .\scripts\run-windows.ps1 -Command brain
    .\scripts\run-windows.ps1 -Command mcp
    .\scripts\run-windows.ps1 -Command doctor
#>
param(
    [ValidateSet("voice", "daemon", "brain", "client", "mcp", "doctor", "windows", "elements", "snap", "build")]
    [string]$Command = "voice",
    [string]$Provider = "",
    [string]$Stt = "",
    [string]$LiveProvider = "",
    [ValidateSet("dry-run", "background", "drive", "guide")]
    [string]$Mode = "drive",
    [switch]$AllowDrive,
    [string]$Private = "",
    [string]$Text = "",
    [string]$Out = "frame.jpg",
    [int]$FrameIntervalMs = 80,
    [ValidateSet("system", "off")]
    [string]$Tts = "off",
    [switch]$ReuseBrain,
    [switch]$NoHud,
    [switch]$Fake,
    [int]$Port = 8765
)

$ErrorActionPreference = 'Stop'
$RepoRoot = Split-Path -Parent $PSScriptRoot
$VenvPy = Join-Path $RepoRoot ".venv\Scripts\python.exe"
$FreefallExe = Join-Path $RepoRoot ".venv\Scripts\freefall.exe"
$ConfigPath = Join-Path $RepoRoot "freefall.windows.toml"
$env:CARGO_TARGET_DIR = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "C:\ff-target" }
$DistBin = Join-Path $RepoRoot "dist\freefall-windows.exe"
$ReleaseBin = Join-Path $env:CARGO_TARGET_DIR "release\freefall-windows.exe"
$DebugBin = Join-Path $env:CARGO_TARGET_DIR "debug\freefall-windows.exe"

function Get-ClientBin {
    if (Test-Path $DistBin) { return $DistBin }
    if (Test-Path $ReleaseBin) { return $ReleaseBin }
    if (Test-Path $DebugBin) { return $DebugBin }
    Write-Host "Compilando freefall-windows.exe (release)..." -ForegroundColor Cyan
    & cargo build --locked --release --manifest-path (Join-Path $RepoRoot "clients\Cargo.toml") -p freefall-windows
    if ($LASTEXITCODE -ne 0) { throw "Build failed" }
    New-Item -ItemType Directory -Force -Path (Split-Path $DistBin) | Out-Null
    Copy-Item -Force $ReleaseBin $DistBin
    return $DistBin
}

function Test-BrainReady([int]$BrainPort) {
    try {
        $client = New-Object System.Net.Sockets.TcpClient
        $ar = $client.BeginConnect("127.0.0.1", $BrainPort, $null, $null)
        if ($ar.AsyncWaitHandle.WaitOne(250)) {
            $client.EndConnect($ar)
            $client.Close()
            return $true
        }
        $client.Close()
    } catch {}
    return $false
}

function Stop-StaleBrainOnPort([int]$BrainPort) {
    $stoppedAny = $false
    try {
        $conns = Get-NetTCPConnection -LocalPort $BrainPort -State Listen -ErrorAction SilentlyContinue
        $pids = $conns | Select-Object -ExpandProperty OwningProcess -Unique
        foreach ($procId in $pids) {
            if (-not $procId -or $procId -le 0) { continue }
            $info = Get-CimInstance Win32_Process -Filter "ProcessId = $procId" -ErrorAction SilentlyContinue
            $cmd = if ($info) { "$($info.Name) $($info.CommandLine)" } else { "" }
            if ($cmd -match "freefall" -and ($cmd -match "serve" -or $cmd -match "freefall\.exe")) {
                Write-Host "Encerrando cérebro antigo na porta $BrainPort (PID $procId)..." -ForegroundColor Yellow
                Stop-Process -Id $procId -Force -ErrorAction SilentlyContinue
                $stoppedAny = $true
            }
        }
    } catch {}

    if ($stoppedAny) {
        $deadline = (Get-Date).AddSeconds(3)
        while ((Get-Date) -lt $deadline -and (Test-BrainReady $BrainPort)) {
            Start-Sleep -Milliseconds 100
        }
    }
}

function Start-BrainIfNeeded {
    if (Test-BrainReady $Port) {
        if ($ReuseBrain) {
            Write-Host "Reutilizando cérebro já ativo em 127.0.0.1:$Port (-ReuseBrain)." -ForegroundColor DarkCyan
            return $null
        }
        Stop-StaleBrainOnPort $Port
        if (Test-BrainReady $Port) {
            throw "A porta $Port ainda está em uso por outro processo. Passe -ReuseBrain para reutilizar ou escolha outro -Port."
        }
    }
    $logDir = Join-Path $env:USERPROFILE ".freefall"
    New-Item -ItemType Directory -Force -Path $logDir | Out-Null
    $outLog = Join-Path $logDir "brain-stdout.log"
    $errLog = Join-Path $logDir "brain-stderr.log"
    $brainArgs = @("serve", "--host", "127.0.0.1", "--port", "$Port", "--config", $ConfigPath)
    if ($Provider) { $brainArgs += @("--provider", $Provider) }
    if ($Stt) { $brainArgs += @("--stt", $Stt) }
    Write-Host "Iniciando cérebro Freefall em 127.0.0.1:$Port..." -ForegroundColor Cyan
    $proc = Start-Process -FilePath $FreefallExe -ArgumentList $brainArgs -WorkingDirectory $RepoRoot -WindowStyle Hidden -RedirectStandardOutput $outLog -RedirectStandardError $errLog -PassThru
    $deadline = (Get-Date).AddSeconds(20)
    while ((Get-Date) -lt $deadline) {
        if ($proc.HasExited) {
            $tail = if (Test-Path $errLog) { (Get-Content $errLog -Tail 15) -join "`n" } else { "" }
            throw "Cérebro encerrou inesperadamente (exit $($proc.ExitCode)):`n$tail"
        }
        if (Test-BrainReady $Port) {
            Write-Host "Cérebro pronto (PID $($proc.Id))." -ForegroundColor Green
            return $proc
        }
        Start-Sleep -Milliseconds 150
    }
    try { $proc.Kill() } catch {}
    throw "Tempo esgotado aguardando o cérebro abrir a porta $Port."
}

switch ($Command) {
    "build" {
        & cargo build --locked --release --manifest-path (Join-Path $RepoRoot "clients\Cargo.toml") -p freefall-windows
        if ($LASTEXITCODE -ne 0) { throw "Build failed" }
        New-Item -ItemType Directory -Force -Path (Split-Path $DistBin) | Out-Null
        Copy-Item -Force $ReleaseBin $DistBin
        Write-Host "Compilado: $DistBin" -ForegroundColor Green
    }
    "doctor" {
        & $FreefallExe doctor --config $ConfigPath
    }
    "brain" {
        $argsList = @("serve", "--host", "127.0.0.1", "--port", "$Port", "--config", $ConfigPath)
        if ($Provider) { $argsList += @("--provider", $Provider) }
        if ($Stt) { $argsList += @("--stt", $Stt) }
        & $FreefallExe @argsList
    }
    "mcp" {
        $env:FREEFALL_CONFIG = $ConfigPath
        if ($Provider) { $env:FREEFALL_PROVIDER = $Provider }
        & $FreefallExe mcp --config $ConfigPath
    }
    "windows" {
        $bin = Get-ClientBin
        & $bin windows
    }
    "elements" {
        $bin = Get-ClientBin
        if (-not $Private) { throw "Passe -Private <app ou pid> para elements" }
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
    "voice" {
        $bin = Get-ClientBin
        $effectiveMode = $Mode
        if ($effectiveMode -eq "drive" -and -not $AllowDrive) {
            Write-Host "Aviso: modo Drive requer -AllowDrive; iniciando em dry-run seguro." -ForegroundColor Yellow
            $effectiveMode = "dry-run"
        }
        $brainProc = Start-BrainIfNeeded
        try {
            $argsList = @(
                "--brain", "ws://127.0.0.1:$Port/v1/session",
                "--daemon", "--live-voice",
                "--mode", $effectiveMode,
                "--frame-interval-ms", "$FrameIntervalMs",
                "--tts", $Tts
            )
            if ($AllowDrive -and $effectiveMode -eq "drive") { $argsList += "--allow-drive" }
            if ($LiveProvider) { $argsList += @("--live-provider", $LiveProvider) }
            if ($Private) { $argsList += @("--private", $Private) }
            if ($NoHud) { $argsList += "--no-hud" }
            if ($Fake) { $argsList += "--fake" }
            Write-Host "Freefall Voz ativo ($effectiveMode, respostas na tela, TTS=$Tts). Atalhos: Ctrl+Shift+Space (Live) | Ctrl+Space (Segurar e Falar) | Ctrl+Alt+Space (Texto) | Esc x2 (Parar)." -ForegroundColor Green
            & $bin @argsList
        } finally {
            if ($brainProc -and -not $brainProc.HasExited) {
                try { $brainProc.Kill() } catch {}
            }
        }
    }
    "daemon" {
        $bin = Get-ClientBin
        $effectiveMode = $Mode
        if ($effectiveMode -eq "drive" -and -not $AllowDrive) {
            $effectiveMode = "dry-run"
        }
        $brainProc = Start-BrainIfNeeded
        try {
            $argsList = @(
                "--brain", "ws://127.0.0.1:$Port/v1/session",
                "--daemon",
                "--mode", $effectiveMode,
                "--frame-interval-ms", "$FrameIntervalMs",
                "--tts", $Tts
            )
            if ($AllowDrive -and $effectiveMode -eq "drive") { $argsList += "--allow-drive" }
            if ($LiveProvider) { $argsList += @("--live-provider", $LiveProvider) }
            if ($Private) { $argsList += @("--private", $Private) }
            if ($NoHud) { $argsList += "--no-hud" }
            if ($Fake) { $argsList += "--fake" }
            & $bin @argsList
        } finally {
            if ($brainProc -and -not $brainProc.HasExited) {
                try { $brainProc.Kill() } catch {}
            }
        }
    }
    "client" {
        $bin = Get-ClientBin
        $effectiveMode = $Mode
        if ($effectiveMode -eq "drive" -and -not $AllowDrive) { $effectiveMode = "dry-run" }
        $argsList = @("--brain", "ws://127.0.0.1:$Port/v1/session", "--mode", $effectiveMode, "--frame-interval-ms", "$FrameIntervalMs", "--tts", $Tts)
        if ($Fake) { $argsList += "--fake" }
        if ($AllowDrive -and $effectiveMode -eq "drive") { $argsList += "--allow-drive" }
        if ($Private) { $argsList += @("--private", $Private) }
        if ($Text) { $argsList += @("--text", $Text) }
        & $bin @argsList
    }
}
