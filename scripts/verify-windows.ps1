# Run the Windows build/test gate locally.
# Usage: powershell -ExecutionPolicy Bypass -File scripts/verify-windows.ps1
$ErrorActionPreference = 'Stop'
Set-Location -Path (Split-Path -Parent $PSScriptRoot)

cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo build --release
.\target\release\palicode.exe --version
$tools = .\target\release\palicode.exe tools
if (-not ($tools -match 'run_shell')) { throw 'run_shell missing from tools' }
.\target\release\palicode.exe doctor --offline
Write-Host 'Windows verification passed.'
