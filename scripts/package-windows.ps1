# Packages the Windows x86_64 portable release archive:
#   dist\OneHundo-x86_64-windows.zip
#   dist\OneHundo-x86_64-windows.zip.sha256
#
# Run from the repository root with PowerShell:
#   pwsh scripts/package-windows.ps1
$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot

cargo build --locked --release --bins

$distDir = Join-Path $repoRoot "dist"
$stageDir = Join-Path $distDir "windows-stage"
$archiveName = "OneHundo-x86_64-windows.zip"
$archivePath = Join-Path $distDir $archiveName
$shaPath = "$archivePath.sha256"

if (Test-Path $stageDir) { Remove-Item -Recurse -Force $stageDir }
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $stageDir "packs") | Out-Null

Copy-Item "target\release\onehundo-desktop.exe" (Join-Path $stageDir "onehundo-desktop.exe")
Copy-Item "target\release\onehundod.exe" (Join-Path $stageDir "onehundod.exe")
Copy-Item "packs\*.onehundo" (Join-Path $stageDir "packs")
if (Test-Path "LICENSE-MIT") { Copy-Item "LICENSE-MIT" (Join-Path $stageDir "LICENSE-MIT") }
if (Test-Path "LICENSE-APACHE") { Copy-Item "LICENSE-APACHE" (Join-Path $stageDir "LICENSE-APACHE") }
if (Test-Path "README.md") { Copy-Item "README.md" (Join-Path $stageDir "README.md") }

if (Test-Path $archivePath) { Remove-Item -Force $archivePath }
Compress-Archive -Path (Join-Path $stageDir "*") -DestinationPath $archivePath -Force

$hash = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
Set-Content -Path $shaPath -Value "$hash  $archiveName" -NoNewline -Encoding ascii
Add-Content -Path $shaPath -Value "`n" -NoNewline -Encoding ascii

Remove-Item -Recurse -Force $stageDir
Write-Host "Packaged $archivePath ($hash)"
