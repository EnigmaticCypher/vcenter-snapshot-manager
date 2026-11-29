# Build the debug executable and copy it to a versioned name:
#   target\debug\snapshot-manager-<version>-<commit>[-dirty].exe
# The name comes from the built exe itself (--version), so it always matches what was compiled.
# Usage: powershell -ExecutionPolicy Bypass -File .\build-debug.ps1

$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

cargo build
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$exe = Join-Path $PSScriptRoot 'target\debug\snapshot-manager.exe'
$id = (& $exe --version | Out-String).Trim()
if (-not $id) { throw 'Could not read the build id from the executable.' }

$dest = Join-Path $PSScriptRoot "target\debug\snapshot-manager-$id.exe"
Copy-Item -LiteralPath $exe -Destination $dest -Force
Write-Host "Built $dest"
