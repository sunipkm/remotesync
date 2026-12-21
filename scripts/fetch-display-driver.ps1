<#
.SYNOPSIS
  Downloads the Virtual Display Driver that the Windows installer carries
  (src-tauri/tauri.windows.conf.json) into target\display\: RemoteSync's
  virtual display for computers with no display turned on (desktop crate,
  remote/vdisplay_win.rs).

.DESCRIPTION
    powershell -ExecutionPolicy Bypass -File scripts\fetch-display-driver.ps1

  The VirtualDrivers project's release, pinned and checked by its SHA-256:
  an MIT-licensed driver signed by SignPath Foundation. Nothing is kept in
  this repository. Run before building the app crate (its build script
  requires the files, even for clippy).
#>
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

$version = '26.12.3'
$sha256 = '9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066'
$url = "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/$version/VirtualDisplayDriver-x64.Driver.Only.zip"
# Absolute: .NET's file calls resolve relative paths against the process's
# directory, not PowerShell's location.
$out = Join-Path (Get-Location).Path 'target\display'
$stamp = Join-Path $out 'version.txt'

if ((Test-Path $stamp) -and ((Get-Content $stamp -Raw).Trim() -eq $version)) {
  Write-Host "Virtual Display Driver ${version}: already in $out"
  exit 0
}
$zip = Join-Path $env:TEMP "VirtualDisplayDriver-$version-x64.zip"
Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $zip
$got = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
if ($got -ne $sha256) {
  Remove-Item $zip -ErrorAction SilentlyContinue
  throw "Virtual Display Driver ${version}: SHA-256 $got, expected $sha256"
}
if (Test-Path $out) { Remove-Item -Recurse -Force $out }
New-Item -ItemType Directory -Force $out | Out-Null
Expand-Archive -Path $zip -DestinationPath $out -Force
Remove-Item $zip -ErrorAction SilentlyContinue
foreach ($f in 'MttVDD.inf', 'MttVDD.dll', 'MttVDD.cat') {
  if (-not (Test-Path (Join-Path $out $f))) { throw "the driver's package lacks $f" }
}
[IO.File]::WriteAllText($stamp, "$version`n")
Write-Host "Virtual Display Driver ${version}: in $out"
