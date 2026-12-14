# Language: en-GB
#Requires -Version 7.2
[CmdletBinding()]
param([switch]$Check)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$cargo = Get-Command cargo -CommandType Application -ErrorAction Stop | Select-Object -First 1
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
if ($Check) {
    & $cargo.Source fmt --manifest-path $manifest --check
    if ($LASTEXITCODE -ne 0) { throw 'Rust formatting check failed.' }
    & $cargo.Source clippy --manifest-path $manifest --locked --all-targets --all-features -- --no-deps
    if ($LASTEXITCODE -ne 0) { throw 'Rust lint check failed.' }
    return
}
$previousFlags = $env:RUSTFLAGS
$previousEncodedFlags = $env:CARGO_ENCODED_RUSTFLAGS
try {
    $flags = @()
    if ($null -ne $previousEncodedFlags) { $flags += @($previousEncodedFlags -split [char]31 | Where-Object { $_ }) }
    elseif ($previousFlags) { $flags += @($previousFlags -split '\s+' | Where-Object { $_ }) }
    $flags += @(
        ('--remap-path-prefix=' + [Environment]::GetFolderPath('UserProfile') + '=/build/user'),
        ('--remap-path-prefix=' + $PSScriptRoot + '=/build/source')
    )
    if ($env:CARGO_HOME) { $flags += ('--remap-path-prefix=' + $env:CARGO_HOME + '=/build/cargo') }
    # The portable executable must start before runtime-tool setup is available.
    $flags += '-Ctarget-feature=+crt-static'
    Remove-Item Env:\RUSTFLAGS -ErrorAction SilentlyContinue
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]31
    & $cargo.Source build --release --manifest-path $manifest
    if ($LASTEXITCODE -ne 0) { throw 'The release build failed.' }
    Write-Host 'Built target\release\EncBy.exe. The engine, icon and licence notices are embedded; no companion source files are required.'
    Write-Host 'Verify the release binary contains no personal build paths before sharing it. Do not include debug symbols or local logs.'
}
finally {
    if ($null -eq $previousFlags) { Remove-Item Env:\RUSTFLAGS -ErrorAction SilentlyContinue } else { $env:RUSTFLAGS = $previousFlags }
    if ($null -eq $previousEncodedFlags) { Remove-Item Env:\CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue } else { $env:CARGO_ENCODED_RUSTFLAGS = $previousEncodedFlags }
}
