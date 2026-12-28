<#
.SYNOPSIS
  Builds the host device's installer for Windows (x64) into dist\, zipped,
  with its checksum: the program as remotesync.exe, the RemoteSync service
  and the virtual display driver (packaging\windows\host.nsi).

.DESCRIPTION
    powershell -ExecutionPolicy Bypass -File scripts\build-host.ps1 [-Install] [-SkipTests] [-KeepOld]

  Prerequisites: Rust (MSVC toolchain) with the Visual Studio Build Tools
  "Desktop development with C++" workload, and NSIS: the one Tauri's
  bundler downloads (scripts\build-windows.ps1), or one that is installed.

.PARAMETER Install
  Run the built installer silently afterwards (in a terminal opened as
  administrator).
.PARAMETER SkipTests
  Skip the tests.
.PARAMETER KeepOld
  Keep earlier builds' installers in dist\ (by default only this one's stay).
#>
[CmdletBinding()]
param([switch]$Install, [switch]$SkipTests, [switch]$KeepOld)

$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

function Step($m) { Write-Host "`n==> $m" -ForegroundColor Cyan }
function Check($what) { if ($LASTEXITCODE -ne 0) { throw "$what failed" } }

# Tauri's folder names its NSIS's version (NSIS-3.13; before, only NSIS):
# the one downloaded last.
$makensis = @(
  Get-ChildItem (Join-Path $env:LOCALAPPDATA 'tauri\NSIS*\makensis.exe') -ErrorAction SilentlyContinue |
    Sort-Object { $_.Directory.CreationTime } -Descending | ForEach-Object FullName
  Join-Path ${env:ProgramFiles(x86)} 'NSIS\makensis.exe'
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $makensis) { throw "NSIS not found. Run scripts\build-windows.ps1 once, or install it from https://nsis.sourceforge.io." }

Step "Virtual display driver"
& (Join-Path $PSScriptRoot 'fetch-display-driver.ps1')

if (-not $SkipTests) {
  Step "Tests"
  cargo test --locked -p remotesync-host; Check "cargo test"
  cargo test --locked -p remotesync-desktop --no-default-features; Check "cargo test"
}

. (Join-Path $PSScriptRoot 'neutral-paths.ps1')
# Alone: with the app in the same build, the desktop crate's viewer would
# come back through feature unification.
Step "Building remotesync-host"
cargo build --release --locked -p remotesync-host; Check "host build"
$version = (& target\release\remotesync-host.exe --version).Split(" ")[1]

Step "Installer"
New-Item -ItemType Directory -Force dist | Out-Null
$dist = (Resolve-Path dist).Path
if (-not $KeepOld) { Get-ChildItem $dist -Filter "RemoteSync-Host_*-setup.*" | Remove-Item -Force }
$source = Join-Path (Get-Location).Path 'target\host-package'
if (Test-Path $source) { Remove-Item -Recurse -Force $source }
New-Item -ItemType Directory -Force (Join-Path $source 'display') | Out-Null
Copy-Item target\release\remotesync-host.exe (Join-Path $source 'remotesync.exe')
Copy-Item src-tauri\icons\icon.ico $source
Copy-Item target\display\MttVDD.* (Join-Path $source 'display')
$exe = Join-Path $source "RemoteSync-Host_${version}_x64-setup.exe"
& $makensis /V2 "/DVERSION=$version" "/DSOURCE=$source" "/DOUTFILE=$exe" packaging\windows\host.nsi; Check "makensis"
# Zipped: a bare .exe trips browser and mail filters.
$zip = Join-Path $dist "RemoteSync-Host_${version}_x64-setup.zip"
Compress-Archive -Path $exe -DestinationPath $zip -Force
# The bare installer too: it's the update file (`remotesync update` runs it).
$bare = Join-Path $dist (Split-Path -Leaf $exe)
Copy-Item $exe $bare -Force
foreach ($f in @($zip, $bare)) {
  $line = "$((Get-FileHash -Algorithm SHA256 $f).Hash.ToLower())  $(Split-Path -Leaf $f)"
  # sha256sum's format, without a BOM.
  [IO.File]::WriteAllText("$f.sha256", "$line`n")
  Write-Host $line
}

if ($Install) {
  Step "Installing"
  $p = Start-Process -FilePath $exe -ArgumentList '/S' -Wait -PassThru
  if ($p.ExitCode -ne 0) { throw "the installer failed ($($p.ExitCode))" }
  Write-Host "Installed" -ForegroundColor Green
}
Write-Host "`nDone: $zip" -ForegroundColor Green
