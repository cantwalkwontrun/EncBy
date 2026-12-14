# Language: en-GB
#Requires -Version 7.2
# Runs the engine's real hash and copy functions on generated files in two runspaces.
[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
$engine = Join-Path $PSScriptRoot '../assets/Compress-VideoLibrary.ps1'
$tokens = $null; $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($engine, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw $errors[0] }
$functions = foreach ($name in 'Test-RunControlBudgetRevision','Test-RunControl','Get-StreamHashValue','Get-FileHashValue','Copy-Checked') {
    $node = $ast.Find({ param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name }, $true)
    if (-not $node) { throw "Missing engine function $name" }
    $node.Extent.Text
}
$definitions = $functions -join [Environment]::NewLine
$native = $ast.Find({ param($n) $n -is [Management.Automation.Language.StringConstantExpressionAst] -and $n.Value.Contains('public static class VideoLibraryDiskSpace') }, $true).Value
# Observe calls and native return values without replacing the Win32 operation.
$line = 'return SetIoHint(stream.SafeFileHandle, 12, ref hint, sizeof(int));'
if (-not $native.Contains($line)) { throw 'Cannot instrument the native I/O hint.' }
$native = $native.Replace($line, @'
bool success = SetIoHint(stream.SafeFileHandle, 12, ref hint, sizeof(int));
MediaIoTrace.Samples.Enqueue(new Tuple<string,bool,bool>(stream.Name, background, success));
return success;
'@)
$native += @'
public static class MediaIoTrace {
    public static readonly System.Collections.Concurrent.ConcurrentQueue<Tuple<string,bool,bool>> Samples =
        new System.Collections.Concurrent.ConcurrentQueue<Tuple<string,bool,bool>>();
}
'@
Add-Type -TypeDefinition $native

$root = Join-Path ([IO.Path]::GetTempPath()) ('encby-io-check-' + [Guid]::NewGuid().ToString('N'))
$null = New-Item -Path $root -ItemType Directory -ErrorAction Stop
try {
    $results = @(1,2 | ForEach-Object -Parallel {
        $ErrorActionPreference = 'Stop'
        . ([ScriptBlock]::Create($using:definitions))
        $dir = [IO.Directory]::CreateDirectory((Join-Path $using:root "worker-$_")).FullName
        $ControlPath = Join-Path $dir 'control.json'
        $original = Join-Path $dir 'generated.bin'; $copy = Join-Path $dir 'copy.bin'
        $script:Restoring = ($_ -eq 2); $script:StopRequested = $false
        $script:ControlState = @{}; $script:CpuBudgetRevision = 0L; $script:CpuBackgroundProcessing = $false
        $script:ControlLastRead = [DateTime]::MinValue
        $OwnerProcessId = 0; $WorkerCancellation = $null
        function Write-FixtureControl([bool] $background) {
            @{ CpuBackgroundProcessing = $background; CpuBudgetRevision = 0; Pause = $false; Stop = $script:Restoring } |
                ConvertTo-Json -Compress | Set-Content -LiteralPath $ControlPath
            $script:ControlLastRead = [DateTime]::MinValue
        }
        function Assert-FreeBytes { }
        function Update-WorkProgress($operation,$done,$total,$elapsed,$unit,$rate,[switch] $Complete) {
            if (-not $Complete -and $done -eq 8MB) { Write-FixtureControl $false }
        }
        try {
            $bytes = [byte[]]::new(17MB); [Random]::new($_).NextBytes($bytes)
            [IO.File]::WriteAllBytes($original, $bytes)
            $expected = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes)).ToLowerInvariant()
            Write-FixtureControl $true
            Test-RunControl
            if ((Copy-Checked $original $copy $dir 0) -cne $expected) { throw 'Copy hash changed' }
            Write-FixtureControl $true
            Test-RunControl
            if ((Get-FileHashValue $copy) -cne $expected) { throw 'Readback hash changed' }
            $samples = @([MediaIoTrace]::Samples.ToArray() | Where-Object { $_.Item1 -in $original,$copy })
            $inputHints = @($samples | Where-Object Item1 -eq $original | ForEach-Object Item2)
            $outputHints = @($samples | Where-Object Item1 -eq $copy | ForEach-Object Item2)
            if (($inputHints -join ',') -cne 'True,False' -or ($outputHints -join ',') -cne 'True,False,True,False') {
                throw 'The copy and readback handles did not observe both live settings.'
            }
            if ($samples.Where({-not $_.Item3}).Count) { throw 'The local filesystem rejected the Windows priority hint.' }
            "Worker $_ passed"
        } finally {
            foreach ($file in @($original,$copy,$ControlPath)) { [IO.File]::Delete($file) }
            [IO.Directory]::Delete($dir)
        }
    } -ThrottleLimit 2)
    if ($results.Count -ne 2) { throw 'Both workers must finish.' }
    $results
} finally { [IO.Directory]::Delete($root) }
