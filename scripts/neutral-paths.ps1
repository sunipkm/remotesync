# Run by the build scripts for Windows before a release build, as
#
#   . (Join-Path $PSScriptRoot 'neutral-paths.ps1')
#
# For what it does, see neutral-paths.sh (keep the two in step).
if ("$env:CARGO_ENCODED_RUSTFLAGS" -notlike '*=/remotesync*') {
  $sep = [string][char]0x1f
  $flags = @()
  if ($env:CARGO_ENCODED_RUSTFLAGS) { $flags += $env:CARGO_ENCODED_RUSTFLAGS }
  elseif ($env:RUSTFLAGS) { $flags += $env:RUSTFLAGS -split ' +' | Where-Object { $_ } }
  $rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE '.rustup' }
  $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
  # The last one that matches is used: from the widest folder to the narrowest.
  $flags += "--remap-path-prefix=$env:USERPROFILE=/home"
  $flags += "--remap-path-prefix=$(Split-Path -Parent $PSScriptRoot)=/remotesync"
  $flags += "--remap-path-prefix=$rustupHome=/rustup"
  $flags += "--remap-path-prefix=$cargoHome=/cargo"
  $env:CARGO_ENCODED_RUSTFLAGS = $flags -join $sep
}
