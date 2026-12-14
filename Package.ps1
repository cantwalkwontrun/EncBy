#Requires -Version 7.2
# Create a Windows Installer package and a no-install ZIP from one verified release.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$OutputDirectory)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$exe = Get-Item -LiteralPath (Join-Path $PSScriptRoot 'target\release\EncBy.exe')
$version = $exe.VersionInfo.ProductVersion
if ($version -notmatch '^\d+\.\d+\.\d+$' -or $exe.VersionInfo.ProductName -ne 'EncBy' -or
    !(Select-String -LiteralPath "$PSScriptRoot\Cargo.toml" -SimpleMatch "version = ""$version""")) {
    throw 'Build EncBy with Build.ps1 before packaging.'
}
$out = [IO.Directory]::CreateDirectory($OutputDirectory).FullName
$scratch = [IO.Directory]::CreateDirectory(("$out-build-" + [guid]::NewGuid().ToString('N'))).FullName
$payload = [IO.Directory]::CreateDirectory("$scratch\payload").FullName
$zip = Join-Path $out "EncBy-$version-portable-x64.zip"
$msi = Join-Path $out "EncBy-$version-setup-x64.msi"
foreach ($path in $zip,$msi,"$out\SHA256SUMS.txt") {
    if (Test-Path -LiteralPath $path) {throw 'Choose a new output directory to keep previous packages intact.'}
}
Copy-Item -LiteralPath $exe.FullName -Destination $payload
Copy-Item -LiteralPath "$PSScriptRoot\LICENSE" -Destination "$payload\LICENSE.txt"
Copy-Item -LiteralPath "$PSScriptRoot\assets\Third-party licences.html" -Destination $payload
Compress-Archive -LiteralPath "$payload\EncBy.exe","$payload\LICENSE.txt","$payload\Third-party licences.html" -DestinationPath $zip
Copy-Item -LiteralPath "$PSScriptRoot\icon.ico" -Destination "$payload\EncBy.ico"
Set-Content -LiteralPath "$payload\EncBy.msi-managed" -Value "EncBy Windows Installer $version" -Encoding ascii
Copy-Item -LiteralPath "$PSScriptRoot\packaging\EncBy.wixproj","$PSScriptRoot\packaging\EncBy.wxs" -Destination $scratch
$licence = (Get-Content -LiteralPath "$payload\LICENSE.txt" -Raw).Trim()
$licence += "`n`nThird-party software is covered by its own terms. See Third-party licences.html."
$body = $licence.Replace('\','\\').Replace('{','\{').Replace('}','\}') -replace '\r?\n','\par '
Set-Content -LiteralPath "$scratch\Licence.rtf" -Encoding ascii -Value ('{\rtf1\ansi\fs18 '+$body+'}')
$env:DOTNET_CLI_TELEMETRY_OPTOUT='1'
$env:DOTNET_ROLL_FORWARD='Major'
dotnet build "$scratch\EncBy.wixproj" -c Release "-p:AppVersion=$version" "-p:Payload=$payload" -o "$scratch\bin"
if ($LASTEXITCODE) {throw 'MSI build failed.'}
$built = @(Get-ChildItem -LiteralPath "$scratch\bin" -Recurse -File -Filter 'EncBy-Setup.msi')
if ($built.Count -ne 1) {throw 'Expected one MSI.'}
Copy-Item -LiteralPath $built[0].FullName -Destination $msi
$hashes = foreach ($path in $msi,$zip) {
    (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash+'  '+[IO.Path]::GetFileName($path)
}
Set-Content -LiteralPath "$out\SHA256SUMS.txt" -Encoding ascii -Value $hashes
$hashes
