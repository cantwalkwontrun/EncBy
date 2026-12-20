#Requires -Version 7.2
# Exercise the real verifier with a previous EncBy EXE and a newer MSI.
# The only installer invocation is replaced by a stub before starting PowerShell.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$OldExe,[Parameter(Mandatory)][string]$Msi,[string]$NewExe)
$ErrorActionPreference='Stop'
$old=Get-Item -LiteralPath $OldExe
$package=Get-Item -LiteralPath $Msi
if ($old.VersionInfo.ProductName -ne 'EncBy' -or $package.Name -notmatch '^EncBy-(\d+\.\d+\.\d+)-setup-x64\.msi$' -or
    [version]$Matches[1] -le [version]$old.VersionInfo.ProductVersion) {throw 'Expected an older EncBy.exe and a newer EncBy MSI.'}
$packageVersion=$Matches[1]
$hash=(Get-FileHash -LiteralPath $package.FullName).Hash
$helper=Get-Content -LiteralPath "$PSScriptRoot\..\assets\Install-Update.ps1" -Raw
$mock=@'
function Invoke-SimulatedMsi {
    param($FilePath,$ArgumentList,[switch]$PassThru,[switch]$Wait,$WindowStyle)
    if ($FilePath -ne (Join-Path ([Environment]::SystemDirectory) 'msiexec.exe') -or
        !$Wait -or !$PassThru -or $WindowStyle -ne 'Hidden' -or
        $ArgumentList -ne ('/i ' + [char]34 + $installer + [char]34 + ' /qn /norestart MSIRESTARTMANAGERCONTROL=Disable')) {
        throw 'Unexpected installer arguments.'
    }
    Set-Content -LiteralPath (Join-Path $folder 'stub-called') -Value 'yes'
    switch($env:ENCBY_TEST_CASE) {
        'installed' {
            $env:ENCBY_CURRENT_EXE=$env:ENCBY_TEST_NEW_EXE
            return @{ExitCode=0}
        }
        'unchanged' { return @{ExitCode=0} }
        'failed-exit' { return @{ExitCode=1603} }
        default { return @{ExitCode=3010} }
    }
}
'@
$code=$mock+[Environment]::NewLine+$helper.Replace('Start-Process -FilePath','Invoke-SimulatedMsi -FilePath').Replace('# Preserve the previous installation',[string]'[Console]::Error.WriteLine($_.Exception.Message); # Preserve the previous installation')
if ($code -match 'Start-Process' -or $code -notmatch 'Invoke-SimulatedMsi -FilePath'){throw 'Refusing to run without the stub.'}
$allowed=@('valid','unchanged','failed-exit')
if($NewExe){
    $new=Get-Item -LiteralPath $NewExe
    if($new.VersionInfo.ProductName -ne 'EncBy' -or $new.VersionInfo.ProductVersion -ne $packageVersion){
        throw 'The new executable must match the MSI version.'
    }
    $allowed+='installed'
}
foreach($case in ($allowed + @('changed','another-window','version-mismatch','wrong-package'))){
    $folder=[IO.Directory]::CreateTempSubdirectory('EncBy Update Test ')
    $gate=$null
    try {
        $lock=Join-Path $folder.FullName 'sessions.lock'
        [IO.File]::WriteAllText($lock,'')
        if ($case -eq 'another-window') { $gate=[IO.File]::Open($lock,'Open','ReadWrite','ReadWrite') }
        $name=if($case -eq 'wrong-package'){'EncBy-200.0.1-setup-x64.msi'}else{$package.Name}
        $file=Join-Path $folder.FullName $name
        Copy-Item -LiteralPath $package.FullName -Destination $file
        if ($case -eq 'changed') {
            $stream=[IO.File]::OpenWrite($file)
            try { $stream.WriteByte(0) } finally { $stream.Dispose() }
        }
        $info=[Diagnostics.ProcessStartInfo]::new((Join-Path ([Environment]::SystemDirectory) 'WindowsPowerShell\v1.0\powershell.exe'))
        $info.CreateNoWindow=$true
        $info.UseShellExecute=$false
        $info.RedirectStandardError=$true
        foreach ($arg in @('-NoLogo','-NoProfile','-NonInteractive','-Command',$code)) { $info.ArgumentList.Add($arg) }
        $info.Environment['ENCBY_TEST_CASE']=$case
        if($NewExe){ $info.Environment['ENCBY_TEST_NEW_EXE']=$new.FullName }
        $info.Environment['ENCBY_PARENT']='99999999'
        $info.Environment['ENCBY_UPDATE_FOLDER']=$folder.FullName
        $info.Environment['ENCBY_UPDATE_NAME']=$name
        $info.Environment['ENCBY_UPDATE_HASH']=$hash
        $info.Environment['ENCBY_UPDATE_SIZE']=[string]$package.Length
        $info.Environment['ENCBY_CURRENT_VERSION']=if($case -eq 'version-mismatch'){'0.0.1'}else{$old.VersionInfo.ProductVersion}
        $info.Environment['ENCBY_CURRENT_EXE']=$old.FullName
        $child=[Diagnostics.Process]::Start($info)
        if (!$child.WaitForExit(20000)){throw 'Helper timed out.'}
        $errorText=$child.StandardError.ReadToEnd()
        $expected=switch($case){'valid' {'restart'} 'installed' {'installed'} 'another-window' {'busy'} default {'failed'}}
        $called=Test-Path -LiteralPath (Join-Path $folder.FullName 'stub-called')
        $receipt=Join-Path $folder.FullName 'last-install.txt'
        if (!(Test-Path -LiteralPath $receipt) -or (Get-Content -LiteralPath $receipt -Raw) -ne $expected -or
            $called -ne ($case -in $allowed) -or
            (Test-Path -LiteralPath $file) -ne ($expected -notin 'installed','restart')){throw "Unexpected result for $case. Called=$called Present=$(Test-Path -LiteralPath $file) Receipt=$([IO.File]::ReadAllText($receipt)) $errorText"}
        "Passed $case"
    } finally {
        if ($gate){$gate.Dispose()}
        foreach($leaf in 'stub-called','sessions.lock','last-install.txt',$name){
            $path=Join-Path $folder.FullName $leaf
            if(Test-Path -LiteralPath $path){Remove-Item -LiteralPath $path}
        }
        Remove-Item -LiteralPath $folder.FullName
    }
}
