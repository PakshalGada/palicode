# Build and install palicode on Windows.
$ErrorActionPreference = 'Stop'
Set-Location -Path $PSScriptRoot

Write-Host 'Building palicode (release)...'
cargo build --release

$metadata = cargo metadata --format-version 1 --no-deps | ConvertFrom-Json
$bin = Join-Path $metadata.target_directory 'release\palicode.exe'
if (-not (Test-Path $bin)) {
    throw "release binary not found at $bin"
}

$dest = Join-Path $env:USERPROFILE '.local\bin'
New-Item -ItemType Directory -Force -Path $dest | Out-Null
Copy-Item -Force $bin (Join-Path $dest 'palicode.exe')

Write-Host "Installed: $(Join-Path $dest 'palicode.exe')"
if (-not (($env:Path -split ';') -contains $dest)) {
    Write-Host "Add to PATH for this session: `$env:Path = `"$dest;`$env:Path`""
    Write-Host "Add permanently: [Environment]::SetEnvironmentVariable('Path', `"$dest;`$env:Path`", 'User')"
}
Write-Host 'Run: palicode'
