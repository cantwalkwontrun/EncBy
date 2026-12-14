# Exercise the production classifier using the single-line diagnostic and real audio.
param([string] $OneDamaged, [string] $TwoDamaged, [string] $Healthy, [string] $ToolDirectory)
$ErrorActionPreference = 'Stop'
$script:FfmpegExe = Join-Path $ToolDirectory 'ffmpeg.exe'
$script:StopRequested = $false
$script:ProbeExe = Join-Path $ToolDirectory 'ffprobe.exe'
$source = Join-Path $PSScriptRoot '../assets/Compress-VideoLibrary.ps1'
$ast = [Management.Automation.Language.Parser]::ParseFile($source, [ref]$null, [ref]$null)
$definition = $ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Get-DamagedAc3Stream'}, $true)
. ([scriptblock]::Create($definition.Extent.Text))

function Invoke-MediaTool($Executable, $Arguments, $Directory, $Name) {
    $details = & $Executable @Arguments 2>&1
    if ($LASTEXITCODE) { throw "$Name failed (exit ${LASTEXITCODE}): $details" }
}

$errorMessage = 'decode failed (exit -1094995529): [ac3 @ example] delta bit allocation strategy reserved'
$failure = [Management.Automation.ErrorRecord]::new([Exception]::new($errorMessage), 'decode',
    [Management.Automation.ErrorCategory]::InvalidData, $null)
foreach ($clip in @($OneDamaged, $TwoDamaged, $Healthy)) {
    $probe = (& $script:ProbeExe -v error -show_streams -of json $clip | Out-String) | ConvertFrom-Json -AsHashtable
    if ($LASTEXITCODE) { throw 'Cannot inspect generated test media.' }
    $track = Get-DamagedAc3Stream $failure $probe $clip (Split-Path -Parent $clip)
    if ($clip -eq $OneDamaged) {
        if ($null -eq $track -or $track.index -ne 1) { throw 'Did not identify the single damaged track.' }
    } elseif ($null -ne $track) {
        throw 'Selected a track when no single damaged track could be confirmed.'
    }
}
