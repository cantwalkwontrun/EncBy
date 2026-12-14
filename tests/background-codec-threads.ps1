# Language: en-GB
#Requires -Version 7.2
[CmdletBinding()]
param([Parameter(Mandatory)] [string] $FfmpegPath)

$ErrorActionPreference = 'Stop'
$ffmpeg = (Get-Item -LiteralPath $FfmpegPath).FullName
$ffprobe = Join-Path ([IO.Path]::GetDirectoryName($ffmpeg)) ('ffprobe' + [IO.Path]::GetExtension($ffmpeg))
if (-not [IO.File]::Exists($ffprobe)) { throw 'Pass the FFmpeg binary from the directory containing FFprobe.' }
$engine = Join-Path $PSScriptRoot '../assets/Compress-VideoLibrary.ps1'
$tokens = $null; $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($engine, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw $errors[0] }
foreach ($name in 'Get-BackgroundCodecThreads','Get-VideoInputThreadArguments','Get-EncoderName','Get-EncoderPixelFormat','Get-VideoEncoderArguments') {
    $node = $ast.Find({ param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name }, $true)
    if (-not $node) { throw "Missing engine function $name" }
    . ([scriptblock]::Create($node.Extent.Text))
}

function Assert-Option([string[]] $Arguments, [string] $Option, [string] $Value) {
    $index = [array]::IndexOf($Arguments,$Option)
    if ($index -lt 0 -or $index -ne [array]::LastIndexOf($Arguments,$Option) -or $Arguments[$index + 1] -cne $Value) {
        throw "Expected exactly one $Option $Value in $($Arguments -join ' ')"
    }
}

$WorkerMode = $false; $MaxConcurrentFiles = 4
$script:CpuBackgroundProcessing = $false; $script:ControlState = @{}
if ((Get-BackgroundCodecThreads) -ne 0) { throw 'Foreground policy unexpectedly limits the codec.' }
if (@(Get-VideoInputThreadArguments 0).Count) { throw 'Foreground input arguments unexpectedly changed.' }
$script:CpuBackgroundProcessing = $true
$fallback = [Math]::Clamp([Environment]::ProcessorCount,1,8)
if ((Get-BackgroundCodecThreads) -ne $fallback) { throw 'Old control data must use the effective processor count capped at eight.' }
foreach ($budget in 1,4,8) {
    $script:ControlState = @{CpuBackgroundCodecThreads=[long]$budget;CpuLimitPercent=25}
    if ((Get-BackgroundCodecThreads) -ne $budget) { throw "Expected published thread budget $budget to be used directly." }
}
$WorkerMode = $true
if ((Get-BackgroundCodecThreads) -ne 2) { throw 'Four concurrent workers did not share the published budget of eight.' }
$script:ControlState.CpuBackgroundCodecThreads = 1
if ((Get-BackgroundCodecThreads) -ne 1) { throw 'Each active file must be able to make progress on the smallest budget.' }

$inputs = @(Get-VideoInputThreadArguments 4)
Assert-Option $inputs '-threads:v' '2'
Assert-Option $inputs '-filter_threads' '2'
$video = @{pix_fmt='yuv420p'}
$Preset = 'ultrafast'; $CRF = 28; $GPUQuality = 26; $GPUPreset = 'p4'
$script:Advanced = @{video_codec='hevc';rate_control='quality'}
foreach ($Encoder in 'nvidia','intel','amd') {
    $original = @(Get-VideoEncoderArguments $video 0)
    $limited = @(Get-VideoEncoderArguments $video 2)
    if (($original -join '|') -cne ($limited -join '|')) { throw "Background policy altered the $Encoder hardware encoder options." }
}
$Encoder = 'cpu'; $script:Advanced.video_codec = 'av1'
Assert-Option @(Get-VideoEncoderArguments $video 0) '-threads:v:0' '8'
$script:Advanced.video_codec = 'hevc'
Assert-Option @(Get-VideoEncoderArguments $video 4) '-x265-params:v:0' 'pools=4:frame-threads=2'

# Six generated raw frames keep input, output and decode entirely local and silent.
$root = Join-Path ([IO.Path]::GetTempPath()) ('encby-codec-threads-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -Path $root -ItemType Directory
$source = Join-Path $root 'generated.yuv'
$output = Join-Path $root 'encoded.mkv'
try {
    $frames = [byte[]]::new(64 * 64 * 3 / 2 * 6)
    [Random]::new(27).NextBytes($frames)
    [IO.File]::WriteAllBytes($source,$frames)
    $inputs = @(Get-VideoInputThreadArguments 2)
    foreach ($codec in 'hevc','h264','av1') {
        $script:Advanced.video_codec = $codec
        $encoding = @(Get-VideoEncoderArguments $video 2)
        if ($codec -eq 'hevc') {
            Assert-Option $encoding '-x265-params:v:0' 'pools=2:frame-threads=2'
        } else {
            Assert-Option $encoding '-threads:v:0' '2'
        }
        $encodeLog = & $ffmpeg -nostdin -hide_banner -loglevel error @inputs -f rawvideo -pixel_format yuv420p -video_size 64x64 -framerate 6 -i $source -an @encoding -n $output 2>&1
        if ($LASTEXITCODE) { throw "Failed to encode $codec using production arguments: $encodeLog" }
        $actual = & $ffprobe -v error -select_streams v:0 -show_entries stream=codec_name -of default=noprint_wrappers=1:nokey=1 $output
        if ($LASTEXITCODE -or $actual -cne $codec) { throw "Expected a $codec stream, found '$actual'." }
        $decoded = & $ffmpeg -nostdin -hide_banner -loglevel error -xerror @inputs -i $output -an -threads:v 1 -f framemd5 -
        if ($LASTEXITCODE -or @($decoded -match '^0,').Count -ne 6) { throw "Could not read back six $codec frames." }
        [IO.File]::Delete($output)
        "$codec passed encode, codec identification and six-frame decode"
    }
} finally {
    [IO.File]::Delete($output)
    [IO.File]::Delete($source)
    [IO.Directory]::Delete($root)
}
