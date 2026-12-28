<#
.SYNOPSIS
  Builds RemoteSync for Windows (x64) into dist\: the NSIS installer (zipped)
  and the headless client (remotesync-cli), with checksums.

.DESCRIPTION
    powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 [-Install] [-SkipTests] [-KeepOld]

  Prerequisites: Rust (MSVC toolchain) with the Visual Studio Build Tools
  "Desktop development with C++" workload, and Node.js 20+. WebView2 is
  part of Windows 10/11. Tauri's bundler downloads NSIS itself.

  Output in dist\:
    RemoteSync_<version>_x64-setup.zip   the installer, zipped (a bare .exe
                                         trips browser and mail filters)
    RemoteSync_<version>_x64-setup.exe   the same, bare: the update file
    remotesync-cli-windows-x86_64.exe
  The installer installs per-user and registers "Send with RemoteSync" in
  Explorer.

.PARAMETER Install
  Run the built installer silently afterwards.
.PARAMETER SkipTests
  Skip the Rust and frontend tests.
.PARAMETER KeepOld
  Keep earlier builds' installers in dist\ (by default only this one's stay).
#>
[CmdletBinding()]
param([switch]$Install, [switch]$SkipTests, [switch]$KeepOld)

$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

function Step($m) { Write-Host "`n==> $m" -ForegroundColor Cyan }
function Need($cmd, $hint) { if (-not (Get-Command $cmd -ErrorAction SilentlyContinue)) { throw "$cmd not found. $hint" } }
# Native commands don't throw on failure: check after each.
function Check($what) { if ($LASTEXITCODE -ne 0) { throw "$what failed" } }

Need cargo "Install Rust from https://rustup.rs (MSVC toolchain)."
Need npm "Install Node.js 20+ from https://nodejs.org."

Step "Virtual display driver"
# Carried by the installer (src-tauri/tauri.windows.conf.json).
& (Join-Path $PSScriptRoot 'fetch-display-driver.ps1')

Step "Frontend"
npm ci --no-audit --no-fund; Check "npm ci"
# The app crate embeds the built frontend, so build it before any cargo step.
npm run build; Check "frontend build"

if (-not $SkipTests) {
  Step "Tests"
  npm test; Check "npm test"
  cargo test --locked --workspace; Check "cargo test"
}

New-Item -ItemType Directory -Force dist | Out-Null
$dist = (Resolve-Path dist).Path

. (Join-Path $PSScriptRoot 'neutral-paths.ps1')
Step "Terminal client"
cargo build --release --locked -p remotesync-cli; Check "CLI build"
$cli = Join-Path $dist "remotesync-cli-windows-x86_64.exe"
Copy-Item target\release\remotesync-cli.exe $cli -Force

Step "App and installer"
# The installer carries this build's own version (a test build's, like
# 0.1.2-dev.4+gabc1234.dirty), as the app reports it.
$version = (& $cli --version).Split(" ")[1]
# As a file: PowerShell mangles quotes passed to a program.
$conf = Join-Path $env:TEMP "remotesync-build-version.json"
[IO.File]::WriteAllText($conf, "{""version"":""$version""}")
npx tauri build --bundles nsis --config $conf; Check "tauri build"
Remove-Item $conf -ErrorAction SilentlyContinue
$setup = Get-ChildItem "target\release\bundle\nsis\*-setup.exe" | Sort-Object LastWriteTime | Select-Object -Last 1
if (-not $setup) { throw "no NSIS installer was built" }
if (-not $KeepOld) {
  # Only this build's installer (and its checksums) in dist\.
  Get-ChildItem $dist -Filter "RemoteSync_*-setup.*" | Remove-Item -Force
}
$zip = Join-Path $dist ([IO.Path]::ChangeExtension($setup.Name, ".zip"))
Compress-Archive -Path $setup.FullName -DestinationPath $zip -Force
# The bare installer too: it's the update file (the updater runs it).
$exe = Join-Path $dist $setup.Name
Copy-Item $setup.FullName $exe -Force

Step "Checksums"
foreach ($f in @($cli, $zip, $exe)) {
  $h = (Get-FileHash -Algorithm SHA256 $f).Hash.ToLower()
  $line = "$h  $(Split-Path -Leaf $f)"
  # sha256sum's format, without a BOM, so `sha256sum -c` reads it anywhere.
  [IO.File]::WriteAllText("$f.sha256", "$line`n")
  Write-Host $line
}

if ($Install) {
  Step "Installing"
  # RemoteSync running from startup (as a service) can't be stopped from
  # here: ask it to quit (it comes back from the new file).
  $installed = Join-Path $env:LOCALAPPDATA "RemoteSync\remotesync.exe"
  if (Test-Path $installed) { & $installed service stop | Out-Null }
  Get-Process remotesync -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Process -FilePath $setup.FullName -ArgumentList '/S' -Wait
  if (Test-Path $installed) { & $installed service start | Out-Null }
  Write-Host "Installed" -ForegroundColor Green
}
Write-Host "`nDone: $((Get-ChildItem dist).Name -join ' ')" -ForegroundColor Green
