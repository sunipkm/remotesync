<#
.SYNOPSIS
  Builds RemoteSync for Windows: the app and its NSIS installer (Tauri bundler).

.DESCRIPTION
    powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 [-Install] [-SkipTests]

  Prerequisites: Rust (MSVC toolchain) with the Visual Studio Build Tools
  "Desktop development with C++" workload, and Node.js 20+. WebView2 is
  part of Windows 10/11. Tauri's bundler downloads NSIS itself.

  Output: target\release\bundle\nsis\RemoteSync_<version>_x64-setup.exe
  (installs per-user, registers "Send with RemoteSync" in Explorer).

.PARAMETER Install
  Run the built installer silently afterwards.
.PARAMETER SkipTests
  Skip the Rust and frontend tests.
#>
[CmdletBinding()]
param([switch]$Install, [switch]$SkipTests)

$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

function Step($m) { Write-Host "`n==> $m" -ForegroundColor Cyan }
function Need($cmd, $hint) { if (-not (Get-Command $cmd -ErrorAction SilentlyContinue)) { throw "$cmd not found. $hint" } }

Need cargo "Install Rust from https://rustup.rs (MSVC toolchain)."
Need npm "Install Node.js 20+ from https://nodejs.org."

Step "Installing frontend dependencies"
npm ci --no-audit --no-fund
if ($LASTEXITCODE -ne 0) { throw "npm ci failed" }

if (-not $SkipTests) {
  Step "Running tests"
  cargo test --workspace
  if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }
  npm test
  if ($LASTEXITCODE -ne 0) { throw "npm test failed" }
}

Step "Building app and installer"
npx tauri build --bundles nsis
if ($LASTEXITCODE -ne 0) { throw "tauri build failed" }
$setup = Get-ChildItem "target\release\bundle\nsis\*-setup.exe" | Sort-Object LastWriteTime | Select-Object -Last 1
Write-Host "Built $($setup.FullName)" -ForegroundColor Green

if ($Install) {
  Step "Installing"
  Get-Process remotesync -ErrorAction SilentlyContinue | Stop-Process -Force
  Start-Process -FilePath $setup.FullName -ArgumentList '/S' -Wait
  Write-Host "Installed" -ForegroundColor Green
}
