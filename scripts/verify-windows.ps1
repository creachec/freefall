param(
    [switch]$SkipFixture,
    [switch]$BuildRelease
)

$ErrorActionPreference = 'Stop'
$RepoRoot = Split-Path -Parent $PSScriptRoot
$VenvPy = Join-Path $RepoRoot ".venv\Scripts\python.exe"
$CargoToml = Join-Path $RepoRoot "clients\Cargo.toml"
$env:CARGO_TARGET_DIR = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "C:\ff-target" }
$env:FREEFALL_PYTHON = $VenvPy
$env:PYTHONUTF8 = "1"

if (-not (Test-Path $VenvPy)) {
    throw "Python virtualenv missing at $VenvPy. Run uv venv --python 3.12 .venv && uv pip install --python .venv\Scripts\python.exe -e '.[dev,voice]'"
}

Write-Host "==> [1/4] Python Windows test suite" -ForegroundColor Cyan
Push-Location $RepoRoot
try {
    & $VenvPy -m pytest -p no:cacheprovider
    if ($LASTEXITCODE -ne 0) { throw "Python pytest failed with exit code $LASTEXITCODE" }

    Write-Host "==> [2/4] Rust workspace tests (locked, with real brain e2e)" -ForegroundColor Cyan
    & cargo test --locked --manifest-path $CargoToml
    if ($LASTEXITCODE -ne 0) { throw "Rust cargo test failed with exit code $LASTEXITCODE" }

    if ($BuildRelease) {
        Write-Host "==> [3/4] Rust release build (freefall-windows.exe)" -ForegroundColor Cyan
        & cargo build --locked --release --manifest-path $CargoToml -p freefall-windows
        if ($LASTEXITCODE -ne 0) { throw "Rust release build failed with exit code $LASTEXITCODE" }
        $Bin = Join-Path $env:CARGO_TARGET_DIR "release\freefall-windows.exe"
        $DistDir = Join-Path $RepoRoot "dist"
        New-Item -ItemType Directory -Force -Path $DistDir | Out-Null
        Copy-Item -Force $Bin (Join-Path $DistDir "freefall-windows.exe")
    } else {
        Write-Host "==> [3/4] Skipping release build (using debug binary)" -ForegroundColor Cyan
        $Bin = Join-Path $env:CARGO_TARGET_DIR "debug\freefall-windows.exe"
    }

    if (-not $SkipFixture -and (Test-Path $Bin)) {
        Write-Host "==> [4/4] Windows UIA fixture & password exclusion smoke check" -ForegroundColor Cyan
        & $VenvPy (Join-Path $RepoRoot "clients\windows\fixture\smoke.py") --client $Bin
        if ($LASTEXITCODE -ne 0) { throw "Windows UIA fixture smoke check failed with exit code $LASTEXITCODE" }
    } else {
        Write-Host "==> [4/4] Fixture smoke check skipped" -ForegroundColor Yellow
    }

    Write-Host "ALL WINDOWS CHECKS PASSED" -ForegroundColor Green
} finally {
    Pop-Location
}
