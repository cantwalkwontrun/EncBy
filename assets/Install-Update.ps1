# Embedded in EncBy. No release metadata is interpolated into PowerShell code.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$folder = $env:ENCBY_UPDATE_FOLDER
$installer = Join-Path $folder $env:ENCBY_UPDATE_NAME
$gate = $null
$file = $null
$result = 'failed'
try {
    $parent = Get-Process -Id ([int]$env:ENCBY_PARENT) -ErrorAction SilentlyContinue
    if ($parent -and !$parent.WaitForExit(60000)) { throw 'Exit timed out.' }
    try {
        $gate = [IO.File]::Open((Join-Path $folder 'sessions.lock'), 'Open', 'ReadWrite', 'None')
    } catch {
        $result = 'busy'
        throw
    }
    # Also cover instances which could not open their profile lock.
    if (Get-Process -Name EncBy -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $env:ENCBY_CURRENT_EXE }) {
        $result = 'busy'
        throw 'EncBy is running.'
    }
    if ($env:ENCBY_UPDATE_NAME -cnotmatch '^EncBy-(\d+\.\d+\.\d+)-setup-x64\.msi$') { throw 'Unexpected installer.' }
    $version = $Matches[1]
    if ([version]$version -le [version]$env:ENCBY_CURRENT_VERSION) { throw 'Older release.' }
    $installed = (Get-Item -LiteralPath $env:ENCBY_CURRENT_EXE).VersionInfo
    if ($installed.ProductName -ne 'EncBy' -or $installed.ProductVersion -ne $env:ENCBY_CURRENT_VERSION) {
        throw 'Installation changed.'
    }
    if ((Get-Item -LiteralPath $installer).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Linked installer.' }
    # Keep the installer read-locked from verification through msiexec completion.
    $file = [IO.File]::Open($installer, 'Open', 'Read', 'Read')
    $sha = [Security.Cryptography.SHA256]::Create()
    try { $digest = [BitConverter]::ToString($sha.ComputeHash($file)).Replace('-','') }
    finally { $sha.Dispose() }
    if ($file.Length -ne [long]$env:ENCBY_UPDATE_SIZE -or
        $digest -ne $env:ENCBY_UPDATE_HASH) {
        throw 'Installer changed.'
    }
    function Read-EncByPackage {
        $engine = $db = $view = $null
        $props = @{}
        try {
            $engine = New-Object -ComObject WindowsInstaller.Installer
            $db = $engine.OpenDatabase($installer, 0)
            $view = $db.OpenView('SELECT * FROM Property')
            $view.Execute()
            while ($row = $view.Fetch()) {
                try { $props[$row.StringData(1)] = $row.StringData(2) }
                finally { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($row) }
            }
            $view.Close()
        } finally {
            # A live Windows Installer database keeps the cached MSI locked.
            foreach ($object in $view,$db,$engine) {
                if ($null -ne $object) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($object) }
            }
        }
        if ($props.ProductName -cne 'EncBy' -or $props.ProductVersion -cne $version -or
            $props.UpgradeCode -ne '{6E0AB2D5-18BD-448D-9D04-E62B3D36C06F}' -or
            $props.ContainsKey('ALLUSERS')) { throw 'Unexpected MSI identity.' }
    }
    Read-EncByPackage
    $msiexec = Join-Path ([Environment]::SystemDirectory) 'msiexec.exe'
    $quoted = [char]34 + $installer + [char]34
    $proc = Start-Process -FilePath $msiexec -ArgumentList ('/i ' + $quoted + ' /qn /norestart MSIRESTARTMANAGERCONTROL=Disable') -PassThru -Wait -WindowStyle Hidden
    if ($proc.ExitCode -eq 3010) { $result = 'restart' }
    elseif ($proc.ExitCode -eq 0 -and (Get-Item -LiteralPath $env:ENCBY_CURRENT_EXE).VersionInfo.ProductVersion -eq $version) {
        $result = 'installed'
    }
} catch {
    # Preserve the previous installation and report the outcome on next launch.
} finally {
    if ($file) { $file.Dispose() }
    if ($result -in 'installed','restart') { Remove-Item -LiteralPath $installer -ErrorAction SilentlyContinue }
    $receipt = Join-Path $folder 'last-install.txt'
    try {
        $output = [IO.File]::Open($receipt, 'CreateNew', 'Write', 'None')
        try {
            $bytes = [Text.Encoding]::ASCII.GetBytes($result)
            $output.Write($bytes,0,$bytes.Length)
        } finally { $output.Dispose() }
    } finally { if ($gate) { $gate.Dispose() } }
}
