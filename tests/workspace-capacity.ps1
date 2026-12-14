# Exercise both real schedulers with generated media and a fixed free-space reading.
param([string]$FfmpegPath = 'C:\ProgramData\chocolatey\lib\ffmpeg\tools\ffmpeg\bin\ffmpeg.exe')
$ErrorActionPreference = 'Stop'
$ffprobe = Join-Path (Split-Path $FfmpegPath) 'ffprobe.exe'
$engine = [IO.File]::ReadAllText((Resolve-Path (Join-Path $PSScriptRoot '../assets/Compress-VideoLibrary.ps1')))
$entry = 'function Get-FreeBytes([string] $Directory) {'
if (-not $engine.Contains($entry)) { throw 'Free-space fixture point is unavailable.' }
$root = Join-Path ([IO.Path]::GetTempPath()) ('encby-capacity-' + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($root)
$seed = Join-Path $root 'seed.mp4'
& $FfmpegPath -nostdin -v error -f lavfi -i 'testsrc2=size=160x120:rate=12' -frames:v 24 -c:v libx264 -threads:v 1 -qp 0 $seed
if ($LASTEXITCODE) { throw 'Could not generate test media.' }
foreach ($mode in 'sequential', 'concurrent') {
    foreach ($atReserve in $false, $true) {
        $case = Join-Path $root "$mode-$atReserve"
        $inputDir = Join-Path $case 'source'
        $output = Join-Path $case 'output'
        $work = Join-Path $case 'work'
        $history = Join-Path $case 'history'
        foreach ($folder in $inputDir, $output, $work, $history) { [void][IO.Directory]::CreateDirectory($folder) }
        $large = Join-Path $inputDir 'large.mp4'
        $small = Join-Path $inputDir 'small.mp4'
        foreach ($path in $large, $small) { [IO.File]::Copy($seed, $path) }
        $stream = [IO.File]::OpenWrite($large)
        try { $stream.SetLength(4MB) } finally { $stream.Dispose() }
        $selection = Join-Path $case 'selected.json'
        [IO.File]::WriteAllText($selection, (ConvertTo-Json @($large, $small)))
        $available = 64MB
        if (-not $atReserve) {
            $available += 2MB
            if ($mode -eq 'concurrent') { $available += 64MB }
        }
        $injected = Join-Path $case 'fixture-engine.ps1'
        [IO.File]::WriteAllText($injected, $engine.Replace($entry, $entry + [Environment]::NewLine + "    return $available"))
        $summary = Join-Path $case 'summary.json'
        & pwsh -NoProfile -NonInteractive -File $injected -SourcePath $inputDir -SelectedPathFile $selection -WorkPath $work -OutputPath $output -Container mkv -CheckpointHistoryPath $history -SummaryPath $summary -ProcessingMode $mode -MaxConcurrentFiles 2 -ReserveGB 0 -MinSavingPercent 0 -CRF 32 -Preset ultrafast -FfmpegPath $FfmpegPath -FfprobePath $ffprobe | Out-Null
        if ($LASTEXITCODE -ne 1) { throw "$case expected one capacity failure (exit $LASTEXITCODE)." }
        $report = Get-Content -Raw -LiteralPath $summary | ConvertFrom-Json
        $failed = @($report.Results | Where-Object Status -eq Failed)
        if ($failed.Count -ne 1 -or $failed[0].SourcePath -ne $large -or $failed[0].Reason -notlike '*working space*') {
            throw "$case did not identify the oversized file in the result list."
        }
        $smallOutput = @(Get-ChildItem -LiteralPath $output -Filter 'small.mkv' -File -Recurse)
        if ($report.SafetyStop -ne $atReserve -or $smallOutput.Count -ne [int](-not $atReserve)) {
            throw "$case did not preserve the storage reserve or admit the smaller file correctly."
        }
        Write-Output "$mode reserve reached=$atReserve passed"
    }
}
