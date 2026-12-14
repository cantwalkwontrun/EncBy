# Language: en-GB
#Requires -Version 7.2
<#
.SYNOPSIS
Processes each video locally, verifies it, then returns the checked result.
.DESCRIPTION
Requires Windows, PowerShell 7.2+, FFmpeg with the selected encoders, and FFprobe. Recurses through
ordinary folders, ignoring non-video files, reparse points and generated outputs.
The default keeps originals and writes matching filenames in a parallel folder.
Only MP4/MKV/MOV/M4V containers are supported for unchanged filenames/extensions.
Select -Container mp4 or mkv to use that container instead; the basename and
relative folders remain unchanged, while the extension changes where required.
Additional input containers are accepted only if their streams pass safety checks.
-ReplaceOriginal uses an atomic same-name replacement with a retained original
backup, and removes that backup only after both files pass SHA-256 verification.
For a changed extension, it publishes without overwrite and verifies the new file
before deleting the exact verified original. Existing destinations are protected.
-MoveOriginals additionally moves verified originals into local storage before
encoding. Their pinned local copies remain until verified return; failures restore
pending originals, and interrupted moves are recovered before new work starts.
Existing HEVC/AV1 is skipped by default. An explicit Matroska conversion can
copy tracks from an MP4, or encode when required by selected filters or audio settings.
or a selected progressive frame-rate cap actually reduces the input rate.
HDR, rotated and complex video inputs remain protected. Interlaced sources require explicit deinterlacing.
-MaxHeight optionally reduces taller videos to the selected maximum height, keeping
display aspect ratio and even output width; smaller sources are never enlarged.
-MaxFrameRate optionally caps progressive frame rate without increasing lower-rate
sources. The default preserves source timing. Deinterlacing uses one output frame per input frame.
Unsupported copied tracks cause a safe failure; tracks are never silently dropped.
Each admitted video is staged, encoded, validated and returned independently.
Concurrent mode admits a bounded number of independent videos within storage limits.
Explicit output parents can group results beneath the selected source folder once;
legacy recovery snapshots retain their recorded destinations. Only owned empty
destination directories are removed, after destination leases have closed.
Ctrl+C stops FFmpeg and leaves a journal for the next run. Reuse the same WorkPath.
No automatic test can establish perceptual quality; inspect samples before bulk use.
ExcludePathFile accepts a UTF-8 JSON array of exact absolute video paths to avoid.
Avoided files are not probed, staged or compressed; journal recovery still runs first.
RunDirectory optionally places transient run logs in a separate ordinary subfolder
of WorkPath. Pending recovery journals remain in jobs. The app archives finished records to local job history and clears their working folders.
#>
[CmdletBinding()]
param(
    [switch]$RestoreOnly,
    [switch]$SelectedRecoveryOnly,
    [string]$SelectedRecoveryFile,
    [string] $SourcePath,
    [string] $WorkPath,
    [string] $OutputPath,
    [ValidateSet('original', 'mp4', 'mkv')] [string] $Container = 'original',
    [ValidatePattern('^\.[a-zA-Z0-9]{1,12}$')] [string] $RecoveredOriginalExtension,
    [string] $SummaryPath,
    [string] $ControlPath,
    [string] $RunDirectory,
    [string] $ExcludePathFile,
    [string] $SelectedPathFile,
    [string] $CheckpointHistoryPath,
    [ValidateRange(0, 2147483647)] [int] $OwnerProcessId = 0,
    [ulong] $OwnerStartFileTime = 0,
    [ValidateRange(0, 51)] [int] $CRF = 20,
    [ValidateSet('ultrafast', 'superfast', 'veryfast', 'faster', 'fast', 'medium', 'slow', 'slower', 'veryslow')]
    [string] $Preset = 'medium',
    [ValidateSet('cpu', 'nvidia', 'intel', 'amd')] [string] $Encoder = 'cpu',
    [ValidateSet('legacy', 'source-root', 'selected-folders')] [string] $OutputScope = 'legacy',
    [string] $AdvancedEncodingJson,
    [ValidateRange(0, 51)] [int] $GPUQuality = 24,
    [ValidateSet('p1', 'p2', 'p3', 'p4', 'p5', 'p6', 'p7')] [string] $GPUPreset = 'p6',
    [ValidateSet('sequential', 'concurrent')] [string] $ProcessingMode = 'sequential',
    [ValidateRange(2, 4)] [int] $MaxConcurrentFiles = 2,
    [ValidateRange(0, 1000000)] [double] $ReserveGB = 100,
    [ValidateRange(0, 99.99)] [double] $MinSavingPercent = 10,
    [switch] $ReplaceOriginal,
    [switch] $MoveOriginals,
    [switch] $IncludeEfficientCodecs,
    [switch] $OmitAuxiliaryDataTracks,
    [ValidateSet(0, 2160, 1440, 1080, 720, 480)] [int] $MaxHeight = 0,
    [ValidateSet('original', '25', '30000/1001', '30', '50', '60000/1001', '60')] [string] $MaxFrameRate = 'original',
    [switch] $DryRun,
    [ValidateRange(0, 2147483647)] [int] $Limit = 0,
    [ValidateRange(0, 1000000)] [double] $MaxBatchGB = 0,
    [string] $FfmpegPath = 'ffmpeg',
    [string] $FfprobePath = 'ffprobe',
    [IO.FileStream] $WorkspaceLease,
    [Threading.CancellationTokenSource] $WorkerCancellation,
    [string] $WorkerSourceBase,
    [string] $WorkerHistoryJson,
    [string] $WorkerCheckpointJson,
    [switch] $WorkerNoSampleLookup,
    [switch] $WorkerDistinctName,
    [string] $ExpectedSourceJson,
    [Collections.Concurrent.ConcurrentBag[IDisposable]] $WorkerOutputOwners,
    [Collections.Concurrent.ConcurrentDictionary[string,object]] $WorkerCapabilityChecks,
    [switch] $WorkerMode
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'This script requires Windows.' }
if ($MoveOriginals -and -not $ReplaceOriginal) { throw 'MoveOriginals requires ReplaceOriginal; media must be returned to its original folders.' }
$Container = $Container.ToLowerInvariant()
$Encoder = $Encoder.ToLowerInvariant(); $GPUPreset = $GPUPreset.ToLowerInvariant(); $ProcessingMode = $ProcessingMode.ToLowerInvariant()
[Globalization.CultureInfo]::CurrentCulture = [Globalization.CultureInfo]::GetCultureInfo('en-GB')
[Globalization.CultureInfo]::CurrentUICulture = [Globalization.CultureInfo]::GetCultureInfo('en-GB')
$script:Advanced = [ordered]@{ video_codec='hevc'; rate_control='quality'; video_bitrate_kbps=2500; multipass=$false; audio_mode='copy'; audio_bitrate_kbps=160; audio_channels='original'; crop_top=0; crop_right=0; crop_bottom=0; crop_left=0; denoise='none'; deinterlace=$false }
$script:DefaultAdvancedJson = $script:Advanced | ConvertTo-Json -Compress
if ($AdvancedEncodingJson) {
    $provided = $AdvancedEncodingJson | ConvertFrom-Json -AsHashtable
    if ($provided -isnot [Collections.IDictionary]) { throw 'Advanced encoding must be an object.' }
    foreach ($key in $provided.Keys) {
        if (-not $script:Advanced.Contains($key)) { throw 'An advanced encoding setting is unsupported.' }
        $script:Advanced[$key] = $provided[$key]
    }
}
if ($script:Advanced.video_codec -notin 'h264','hevc','av1' -or $script:Advanced.rate_control -notin 'quality','bitrate' -or
    $script:Advanced.audio_mode -notin 'copy','aac','opus' -or $script:Advanced.audio_channels -notin 'original','mono','stereo' -or
    $script:Advanced.denoise -notin 'none','light','medium') { throw 'Choose supported video, audio and filter settings.' }
foreach ($key in 'video_bitrate_kbps','audio_bitrate_kbps','crop_top','crop_right','crop_bottom','crop_left') {
    if ($script:Advanced[$key] -isnot [long] -and $script:Advanced[$key] -isnot [int] -and $script:Advanced[$key] -isnot [System.Numerics.BigInteger]) { throw 'Encoding bitrate and crop values must be whole numbers.' }
    $value = [long]$script:Advanced[$key]
    if ($key.StartsWith('crop_')) { if ($value -lt 0 -or $value -gt 8192 -or $value % 2) { throw 'Crop values must be even pixels from 0 to 8192.' } }
    elseif ($key -eq 'video_bitrate_kbps') { if ($value -lt 100 -or $value -gt 200000) { throw 'Video bitrate must be from 100 to 200000 kbit/s.' } }
    elseif ($value -lt 32 -or $value -gt 512) { throw 'Audio bitrate must be from 32 to 512 kbit/s.' }
}
if ($script:Advanced.multipass -isnot [bool] -or $script:Advanced.deinterlace -isnot [bool]) { throw 'Encoding switches must be true or false.' }
if ($script:Advanced.multipass -and ($Encoder -ne 'cpu' -or $script:Advanced.video_codec -ne 'h264' -or $script:Advanced.rate_control -ne 'bitrate')) { throw 'Two-pass encoding requires CPU H.264 and average bitrate.' }
if ($script:Advanced.audio_mode -eq 'copy' -and $script:Advanced.audio_channels -ne 'original') { throw 'Choose AAC or Opus before changing audio channels.' }
if ($script:Advanced.audio_mode -eq 'opus' -and $Container -eq 'mp4') { throw 'Choose MKV for Opus audio compatibility.' }

$script:Language = 'en-GB'
$script:EncoderVersion = 1
$script:ReserveBytes = [long][Math]::Ceiling($ReserveGB * 1GB)
$script:HeadroomBytes = 64MB
$script:Counts = [ordered]@{ Examined = 0; Eligible = 0; Encoded = 0; Remuxed = 0; Published = 0; Replaced = 0; Skipped = 0; Failed = 0 }
$script:StopBatch = $false
$script:DeferredReturnSources = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
$script:RecoveryWarnings = [Collections.Generic.List[string]]::new()
$script:SelectedRecoveryResults = [ordered]@{}
$script:HeldRecoverySources = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
$script:LogPath = $null
$script:ProgressPath = $null
$script:Results = [Collections.Generic.List[object]]::new()
$script:ExcludedPaths = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
$script:SelectedPaths = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
$script:SelectedOrder = [Collections.Generic.List[string]]::new()
$script:SelectionActive = $false
$script:RecoveredJobs = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
$script:RecoveredMissingSources = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
$script:DistinctNames = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
if ($WorkerMode -and $WorkerDistinctName) { [void]$script:DistinctNames.Add($SourcePath) }
$script:CompletedOutputs = [Collections.Generic.Dictionary[string,Collections.Generic.List[hashtable]]]::new([StringComparer]::OrdinalIgnoreCase)
$script:ArchivedJournals = [Collections.Generic.Dictionary[string,hashtable]]::new([StringComparer]::OrdinalIgnoreCase)
$script:OutputRoot = $null
$script:OutputDirectoryOwners = [Collections.Concurrent.ConcurrentBag[IDisposable]]::new()
if ($null -ne $WorkerOutputOwners) { $script:OutputDirectoryOwners = $WorkerOutputOwners }
$script:Restoring = $false
$script:RecoveryActive = $false
$script:StopRequested = $false
$script:StoppedAfterCurrentVideo = $false
$script:ExpectedSourceStamps = [Collections.Generic.Dictionary[string,object]]::new([StringComparer]::OrdinalIgnoreCase)
$script:ExpectedSourceHolds = [Collections.Generic.Dictionary[string,string]]::new([StringComparer]::OrdinalIgnoreCase)
$script:ControlLastRead = [DateTime]::MinValue
$script:OwnerLastCheck = [DateTime]::MinValue
$script:ControlState = @{ Pause = $false; Stop = $false }
$script:CpuBudgetRevision = 0L
$script:CpuBackgroundProcessing = $false
$script:CpuRateWarmup = @{}
$script:ObservedBytesAtBudgetChange = 0L
$script:ObservedSecondsAtBudgetChange = 0.0
$script:ProgressSequence = 0L
$script:ProgressOperationSerial = 0L
$script:FinishedInputBytes = 0L
$script:FinishedBytesAtBudgetChange = 0L
$script:ConcurrentTimer = $null
$script:ConcurrentBudgetStart = 0.0
$script:WorkflowVersion = 2
$script:Batch = $null
$script:CurrentJob = $null
$script:CurrentPhase = ''
$script:Rates = @{}
$script:SafetyStopReason = ''
$script:RunError = $null
$script:CapabilityChecks = if ($null -ne $WorkerCapabilityChecks) { $WorkerCapabilityChecks } else {
    [Collections.Concurrent.ConcurrentDictionary[string,object]]::new([StringComparer]::Ordinal)
}
$script:CompletedFileCount = 0
$script:QueuedBytesRemaining = 0L
$script:QueuedSizes = [Collections.Generic.Dictionary[string,long]]::new([StringComparer]::OrdinalIgnoreCase)
$script:ObservedInputBytes = 0L
$script:ObservedProcessingSeconds = 0.0
$script:RecentProcessingCost = 0.0
$script:PausedSeconds = 0.0
$script:EtaState = $null
$script:CurrentTransactionTimer = $null
$script:TransactionPauseStart = 0.0
$script:TotalFileCount = 0
$script:ProgressLastWrite = [DateTime]::MinValue
if ($PSStyle.PSObject.Properties.Name -contains 'Progress') { $PSStyle.Progress.View = 'Classic' }
$ProgressPreference = 'Continue'
$script:Extensions = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
foreach ($extension in '.mp4', '.mkv', '.mov', '.avi', '.m4v', '.wmv', '.ts', '.mts', '.m2ts', '.webm', '.mpg', '.mpeg', '.vob', '.flv', '.f4v', '.3gp', '.3g2', '.ogv', '.asf', '.m2v', '.mpe', '.qt') {
    [void]$script:Extensions.Add($extension)
}

if (-not ('VideoLibraryDiskSpace' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Text;
using System.Security.Cryptography;
using System.Threading;
using System.Threading.Tasks;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class VideoLibraryDiskSpace {
    // Only use the fast path for canonical terminal records outside an exact
    // selection. Keep the full reader for matches, legacy data and diagnostics.
    // The caller has already verified the checksum while holding a read lock.
    public static bool UnrelatedHistory(byte[] bytes, string id, HashSet<string> selected) {
        try {
            using var document = System.Text.Json.JsonDocument.Parse(bytes);
            var row = document.RootElement;
            if (row.GetProperty("WorkflowVersion").GetInt32() != 2 ||
                row.GetProperty("Language").GetString() != "en-GB" ||
                row.GetProperty("LocalOriginalOnly").GetBoolean()) return false;
            var state = row.GetProperty("State").GetString();
            if (state != "Complete" && state != "Restored" && state != "Skipped") return false;
            var mode = row.GetProperty("Mode").GetString();
            if (mode != "Keep" && mode != "Move" && mode != "Replace") return false;
            var source = row.GetProperty("SourcePath").GetString();
            var output = row.GetProperty("OutputPath").GetString();
            if (String.IsNullOrEmpty(source) || String.IsNullOrEmpty(output) ||
                !Path.IsPathFullyQualified(source) || !Path.IsPathFullyQualified(output) ||
                selected.Contains(Path.GetFullPath(source)) || selected.Contains(Path.GetFullPath(output)) ||
                !row.GetProperty("UpdatedUtc").TryGetDateTime(out _)) return false;
            var key = source.ToUpperInvariant() + "|" + output.ToUpperInvariant() + "|" + mode;
            return String.Equals(Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(key))),
                id, StringComparison.OrdinalIgnoreCase);
        } catch (Exception ex) when (ex is System.Text.Json.JsonException || ex is KeyNotFoundException ||
            ex is InvalidOperationException || ex is ArgumentException || ex is FormatException) {
            return false;
        }
    }
    [DllImport("kernel32.dll", EntryPoint = "GetDiskFreeSpaceExW", CharSet = CharSet.Unicode, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetDiskFreeSpaceExNative(string directory, out ulong available, out ulong total, out ulong free);
    public static bool GetDiskFreeSpaceEx(string directory, out ulong available, out ulong total, out ulong free) {
        return GetDiskFreeSpaceExNative(NativePath(directory), out available, out total, out free);
    }
    [DllImport("kernel32.dll", EntryPoint = "CreateFileW", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeFileHandle CreateFile(string path, uint access, uint sharing, IntPtr security, uint creation, uint flags, IntPtr template);
    [StructLayout(LayoutKind.Sequential)]
    public struct FileDisposition { [MarshalAs(UnmanagedType.U1)] public bool DeleteFile; }
    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool SetFileInformationByHandle(SafeFileHandle handle, int informationClass, ref FileDisposition information, uint size);
    [DllImport("kernel32.dll", EntryPoint = "SetFileInformationByHandle", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetIoHint(SafeFileHandle handle, int informationClass, ref long information, uint size);
    public static bool TrySetMediaIoPriority(FileStream stream, bool background) {
        // FileIoPriorityHintInfo takes an 8-byte-aligned, 4-byte PRIORITY_HINT.
        // Some devices ignore this scheduling hint; media verification still runs.
        long hint = background ? 1L : 2L; // IoPriorityHintLow or IoPriorityHintNormal
        return SetIoHint(stream.SafeFileHandle, 12, ref hint, sizeof(int));
    }
    [StructLayout(LayoutKind.Sequential)]
    internal struct FileInformation {
        public uint attributes, creationLow, creationHigh, accessLow, accessHigh, writeLow, writeHigh;
        public uint volume, sizeHigh, sizeLow, links, indexHigh, indexLow;
    }
    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    internal static extern bool GetFileInformationByHandle(SafeFileHandle handle, out FileInformation information);
    public static bool IsOrdinarySingleLink(FileStream stream) {
        FileInformation information;
        if (!GetFileInformationByHandle(stream.SafeFileHandle, out information))
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        return (information.attributes & 0x410) == 0 && information.links == 1;
    }
    public static string NativePath(string path) {
        string full=VideoLibraryProjectedDirectory.NormalisePath(path);
        return full.StartsWith(@"\\",StringComparison.Ordinal)?@"\\?\UNC\"+full.Substring(2):@"\\?\"+full;
    }
    public static SafeFileHandle OpenForVerifiedDelete(string path) {
        var handle = CreateFile(NativePath(path), 0x80010000, 1, IntPtr.Zero, 3, 0x08000000, IntPtr.Zero);
        if (handle.IsInvalid) { int error = Marshal.GetLastWin32Error(); handle.Dispose(); throw new System.ComponentModel.Win32Exception(error); }
        return handle;
    }
    public static FileStream OpenOrdinaryTemporaryRead(string path) {
        string full=VideoLibraryProjectedDirectory.NormalisePath(path);
        string native=full.StartsWith(@"\\",StringComparison.Ordinal)?@"\\?\UNC\"+full.Substring(2):@"\\?\"+full;
        var handle=CreateFile(native,0x80000000,1,IntPtr.Zero,3,0x08200000,IntPtr.Zero);
        if(handle.IsInvalid){int error=Marshal.GetLastWin32Error();handle.Dispose();throw new System.ComponentModel.Win32Exception(error);}
        FileStream stream=null;
        try {
            stream=new FileStream(handle,FileAccess.Read,4*1024*1024,false);
            if(!IsOrdinarySingleLink(stream))throw new IOException("An existing temporary must be an ordinary single-link file; it has been retained.");
            return stream;
        }catch{if(stream!=null)stream.Dispose();else handle.Dispose();throw;}
    }
    public static string ArtifactIdentity(FileStream stream) {
        FileInformation info;
        if(!GetFileInformationByHandle(stream.SafeFileHandle,out info))
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        if((info.attributes&0x410)!=0||info.links!=1||(info.indexHigh==0&&info.indexLow==0)||
           (info.creationHigh==0&&info.creationLow==0))
            throw new IOException("EncBy requires an ordinary single-link file with a stable identity.");
        return $"{info.volume:x8}:{info.indexHigh:x8}{info.indexLow:x8}:{info.creationHigh:x8}{info.creationLow:x8}";
    }
    private static FileStream ReadWriteArtifact(SafeFileHandle handle) {
        FileStream stream=null;
        try {
            stream=new FileStream(handle,FileAccess.ReadWrite,4*1024*1024,false);
            ArtifactIdentity(stream);
            return stream;
        } catch {if(stream!=null)stream.Dispose();else handle.Dispose();throw;}
    }
    public static void DeleteArtifactOnClose(FileStream stream) {
        var disposition=new FileDisposition{DeleteFile=true};
        if(!SetFileInformationByHandle(stream.SafeFileHandle,4,ref disposition,1))
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error(),"Cannot retire the verified temporary file.");
    }
    public static FileStream OpenTransfer(string path,bool create) {
        var handle=CreateFile(NativePath(path),0xc0010000,0,IntPtr.Zero,create?1U:3U,0x08200000,IntPtr.Zero);
        if(handle.IsInvalid){int error=Marshal.GetLastWin32Error();handle.Dispose();throw new System.ComponentModel.Win32Exception(error);}
        return ReadWriteArtifact(handle);
    }
    public static bool SameBytes(byte[] first,byte[] second,int count) {
        return new ReadOnlySpan<byte>(first,0,count).SequenceEqual(new ReadOnlySpan<byte>(second,0,count));
    }
    public static void ReadWholeChunk(Stream stream,byte[] buffer,int count) {
        int offset=0;
        while(offset<count) {
            int received=stream.Read(buffer,offset,count-offset);
            if(received==0)throw new EndOfStreamException("The file ended before the recorded bytes could be read.");
            offset+=received;
        }
    }
    public static FileStream OpenMediaLease(string path,bool existingOnly,out bool recovered) {
        recovered=false;
        string native=NativePath(path);
        bool created=false;
        SafeFileHandle handle=null;
        if(!existingOnly) {
            // An active lease is exclusive at the server, including when
            // another app instance or a mapped/UNC alias uses the same file.
            handle=CreateFile(native,0xc0010000,0,IntPtr.Zero,1,0x04200002,IntPtr.Zero);
            created=!handle.IsInvalid;
            if(!created) {
                int error=Marshal.GetLastWin32Error();handle.Dispose();
                if(error!=80&&error!=183)throw new System.ComponentModel.Win32Exception(error);
            }
        }
        if(!created) {
            handle=CreateFile(native,0xc0010000,0,IntPtr.Zero,3,0x00200000,IntPtr.Zero);
            if(handle.IsInvalid) {
                int error=Marshal.GetLastWin32Error();handle.Dispose();
                if(existingOnly&&(error==2||error==3))return null;
                throw new System.ComponentModel.Win32Exception(error,"A media lease is active or cannot be opened exclusively.");
            }
        }
        var stream=ReadWriteArtifact(handle);
        try {
            byte[] marker=Encoding.UTF8.GetBytes("Media Foundry media lease 1\n"+ArtifactIdentity(stream)+"\n"+Path.GetFileName(path).ToUpperInvariant()+"\n");
            if(created) {
                stream.Write(marker,0,marker.Length);
                stream.Flush(true);
            } else {
                if(stream.Length!=marker.Length)throw new IOException("An existing media lock has no matching ownership record and was retained.");
                byte[] current=new byte[marker.Length];
                ReadWholeChunk(stream,current,current.Length);
                if(!SameBytes(current,marker,marker.Length))throw new IOException("An existing media lock has no matching ownership record and was retained.");
                DeleteArtifactOnClose(stream);
                recovered=true;
            }
            return stream;
        } catch {stream.Dispose();throw;}
    }
}
public sealed class VideoLibraryValidationException : ArgumentException {
    public VideoLibraryValidationException(string message) : base(message) {}
}
// Resolve only the three configured directory trees, before staging or media
// mutation. Missing descendants are projected from a protected existing parent.
// Final handle paths resolve SUBST/mapped-drive aliases; ancestor identities also
// detect aliases exposed through different local/UNC names.
public sealed class VideoLibraryProjectedDirectory : IDisposable {
    private sealed class Node { public uint Volume, High, Low; public string Suffix; }
    private readonly List<SafeFileHandle> handles = new List<SafeFileHandle>();
    private readonly List<Node> nodes = new List<Node>();
    public string CanonicalPath { get; private set; }
    public bool FullyExisting { get; private set; }
    [DllImport("kernel32.dll",EntryPoint="CreateFileW",CharSet=CharSet.Unicode,SetLastError=true)] private static extern SafeFileHandle Open(string path,uint access,uint share,IntPtr security,uint disposition,uint flags,IntPtr template);
    [DllImport("kernel32.dll",EntryPoint="GetFinalPathNameByHandleW",CharSet=CharSet.Unicode,SetLastError=true)] private static extern uint FinalPath(SafeFileHandle handle,StringBuilder path,uint capacity,uint flags);
    private static bool UnsafePart(string part) {
        return part=="."||part==".."||part.EndsWith(".",StringComparison.Ordinal)||part.EndsWith(" ",StringComparison.Ordinal)||part.IndexOfAny(new[]{':','\0','?','*','"','<','>','|'})>=0;
    }
    public static string NormalisePath(string path) {
        if(String.IsNullOrWhiteSpace(path))throw new IOException("An absolute ordinary directory path is required.");
        string text=path.Replace('/','\\');
        if(text.StartsWith(@"\\?\",StringComparison.Ordinal)) {
            string tail=text.Substring(4);
            if(tail.StartsWith(@"UNC\",StringComparison.OrdinalIgnoreCase))text=@"\\"+tail.Substring(4);
            else if(tail.Length>=3&&((tail[0]>='A'&&tail[0]<='Z')||(tail[0]>='a'&&tail[0]<='z'))&&tail[1]==':'&&tail[2]=='\\')text=tail;
            else throw new IOException("Only ordinary DOS and UNC directory paths are supported; device namespaces are refused.");
        }
        if(!Path.IsPathFullyQualified(text)||text.StartsWith(@"\\.\",StringComparison.Ordinal)||text.IndexOf('\0')>=0)
            throw new IOException("Only absolute ordinary DOS and UNC directory paths are supported.");
        string root=Path.GetPathRoot(text);
        if(root.StartsWith(@"\\",StringComparison.Ordinal)) {
            foreach(string part in root.Substring(2).Split(new[]{'\\'},StringSplitOptions.RemoveEmptyEntries))if(UnsafePart(part))throw new IOException("UNC directory names cannot contain ambiguous or invalid components.");
        }
        foreach(string part in text.Substring(root.Length).Split(new[]{'\\'},StringSplitOptions.RemoveEmptyEntries))
            if(UnsafePart(part))throw new IOException("Directory paths cannot contain relative components, alternate streams or ambiguous names.");
        return Path.GetFullPath(text);
    }
    private static string HandlePath(SafeFileHandle handle) {
        var text=new StringBuilder(1024);uint size=FinalPath(handle,text,(uint)text.Capacity,0);
        if(size>=text.Capacity){text=new StringBuilder(checked((int)size+1));size=FinalPath(handle,text,(uint)text.Capacity,0);}
        if(size==0||size>=text.Capacity)throw new IOException("The physical directory location could not be resolved safely.",new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error()));
        return NormalisePath(text.ToString());
    }
    public static VideoLibraryProjectedDirectory Create(string path) {
        var value=new VideoLibraryProjectedDirectory();
        try {
            string full=NormalisePath(path),root=Path.GetPathRoot(full),current=root;
            string[] parts=full.Substring(root.Length).Split(new[]{'\\'},StringSplitOptions.RemoveEmptyEntries);
            for(int depth=0;depth<=parts.Length;depth++) {
                string native=current.StartsWith(@"\\",StringComparison.Ordinal)?@"\\?\UNC\"+current.Substring(2):@"\\?\"+current;
                // Listing access is required for Windows to enforce delete sharing.
                var handle=Open(native,1,3,IntPtr.Zero,3,0x02200000,IntPtr.Zero);
                if(handle.IsInvalid) {
                    int error=Marshal.GetLastWin32Error();handle.Dispose();
                    if(depth>0&&(error==2||error==3)) {
                        for(int index=depth-1;index<parts.Length;index++)value.CanonicalPath=Path.Combine(value.CanonicalPath,parts[index]);
                        return value;
                    }
                    throw new IOException("A configured directory could not be protected for physical topology checks.",new System.ComponentModel.Win32Exception(error));
                }
                value.handles.Add(handle);VideoLibraryDiskSpace.FileInformation info;
                if(!VideoLibraryDiskSpace.GetFileInformationByHandle(handle,out info)||(info.attributes&0x410)!=0x10||(info.indexHigh==0&&info.indexLow==0))
                    throw new IOException("Configured directories require ordinary, stable directory identities without links or junctions.");
                value.CanonicalPath=HandlePath(handle);
                value.nodes.Add(new Node{Volume=info.volume,High=info.indexHigh,Low=info.indexLow,Suffix=String.Join(@"\",parts,depth,parts.Length-depth)});
                if(depth<parts.Length)current=Path.Combine(current,parts[depth]);
            }
            value.FullyExisting=true;
            return value;
        }catch{value.Dispose();throw;}
    }
    public static VideoLibraryProjectedDirectory FileLocation(string path) {
        string full=NormalisePath(path),name=Path.GetFileName(full),parent=Path.GetDirectoryName(full);
        if(String.IsNullOrEmpty(name)||String.IsNullOrEmpty(parent))throw new IOException("A source file requires an ordinary parent directory.");
        var value=Create(parent);value.CanonicalPath=Path.Combine(value.CanonicalPath,name);
        foreach(var node in value.nodes)node.Suffix=Path.Combine(node.Suffix,name);
        return value;
    }
    private static bool PathsOverlap(string first,string second) {
        first=first.TrimEnd('\\');second=second.TrimEnd('\\');
        return first.Length==0||second.Length==0||first.Equals(second,StringComparison.OrdinalIgnoreCase)||first.StartsWith(second+@"\",StringComparison.OrdinalIgnoreCase)||second.StartsWith(first+@"\",StringComparison.OrdinalIgnoreCase);
    }
    public bool Overlaps(VideoLibraryProjectedDirectory other) {
        if(PathsOverlap(CanonicalPath,other.CanonicalPath))return true;
        foreach(var first in nodes)foreach(var second in other.nodes)
            if(first.Volume==second.Volume&&first.High==second.High&&first.Low==second.Low&&PathsOverlap(first.Suffix,second.Suffix))return true;
        return false;
    }
    public void Dispose(){for(int index=handles.Count-1;index>=0;index--)handles[index].Dispose();handles.Clear();}
}
// Own only directories created atomically through a pinned parent handle.
// Disposition deletion is non-recursive and Windows refuses a non-empty folder.
public sealed class VideoLibraryOutputDirectories : IDisposable {
    private readonly List<Tuple<SafeFileHandle,bool,int,string>> handles = new List<Tuple<SafeFileHandle,bool,int,string>>();
    private string cleanupPrefix;
    private sealed class RecordedEvidence {
        public string Path,Hash;
        public uint Volume,High,Low,CreatedHigh,CreatedLow;
    }
    private readonly Dictionary<string,RecordedEvidence> evidence = new Dictionary<string,RecordedEvidence>(StringComparer.OrdinalIgnoreCase);
    private static int evidenceRetirementFailures;
    public static int EvidenceRetirementFailures { get { return Interlocked.CompareExchange(ref evidenceRetirementFailures,0,0); } }
    [StructLayout(LayoutKind.Sequential)] private struct Unicode { public ushort length, maximum; public IntPtr buffer; }
    [StructLayout(LayoutKind.Sequential)] private struct Attributes { public uint length; public IntPtr root, name; public uint attributes; public IntPtr descriptor, quality; }
    [StructLayout(LayoutKind.Sequential)] private struct IoStatus { public IntPtr status; public UIntPtr information; }
    [DllImport("ntdll.dll")] private static extern int NtCreateFile(out SafeFileHandle handle,uint access,ref Attributes attributes,out IoStatus io,IntPtr allocation,uint fileAttributes,uint share,uint disposition,uint options,IntPtr extended,uint extendedLength);
    [DllImport("kernel32.dll",EntryPoint="CreateFileW",CharSet=CharSet.Unicode,SetLastError=true)] private static extern SafeFileHandle Open(string path,uint access,uint share,IntPtr security,uint disposition,uint flags,IntPtr template);
    private static SafeFileHandle Existing(string path) {
        var handle=Open(path,0,7,IntPtr.Zero,3,0x02200000,IntPtr.Zero);
        if(handle.IsInvalid){int error=Marshal.GetLastWin32Error();handle.Dispose();throw new System.ComponentModel.Win32Exception(error);}return handle;
    }
    private static void Check(SafeFileHandle handle) {
        VideoLibraryDiskSpace.FileInformation info;
        if(!VideoLibraryDiskSpace.GetFileInformationByHandle(handle,out info)||(info.attributes&0x410)!=0x10)
            throw new IOException("Output folders must be ordinary directories without links.");
    }
    public static VideoLibraryOutputDirectories Create(string path, string selectedOutputRoot) {
        var owner=new VideoLibraryOutputDirectories();
        owner.cleanupPrefix=Path.GetFullPath(selectedOutputRoot).TrimEnd('\\')+"\\";
        try {
            string full=Path.GetFullPath(path),root=Path.GetPathRoot(full);var parent=Existing(root);Check(parent);owner.handles.Add(Tuple.Create(parent,false,0,root));
            string current=root;int depth=0;
            foreach(string part in full.Substring(root.Length).Split(new[]{'\\','/'},StringSplitOptions.RemoveEmptyEntries)) {
                if(part=="."||part=="..")throw new IOException("Relative output components are not supported.");
                IntPtr text=Marshal.StringToHGlobalUni(part),name=IntPtr.Zero;SafeFileHandle child=null;bool created=false;
                try {
                    var unicode=new Unicode{length=checked((ushort)(part.Length*2)),maximum=checked((ushort)(part.Length*2+2)),buffer=text};
                    name=Marshal.AllocHGlobal(Marshal.SizeOf(typeof(Unicode)));Marshal.StructureToPtr(unicode,name,false);
                    var attributes=new Attributes{length=(uint)Marshal.SizeOf(typeof(Attributes)),root=parent.DangerousGetHandle(),name=name,attributes=0x40};IoStatus io;
                    int status=NtCreateFile(out child,0x110080,ref attributes,out io,IntPtr.Zero,0x10,3,2,0x200021,IntPtr.Zero,0);
                    current=Path.Combine(current,part);
                    if(status==unchecked((int)0xc0000035)){if(child!=null)child.Dispose();child=Existing(current);}
                    else if(status<0){if(child!=null)child.Dispose();throw new IOException("Output directory creation failed ("+status+").");}
                    else created=true;
                    owner.handles.Add(Tuple.Create(child,created,++depth,current));Check(child);parent=child;
                } finally {if(name!=IntPtr.Zero)Marshal.FreeHGlobal(name);Marshal.FreeHGlobal(text);}
            }
            return owner;
        }catch{owner.Dispose();throw;}
    }
    public sealed class OwnedDirectory {
        public string Path { get; set; }
        public uint VolumeSerial { get; set; }
        public uint FileIndexHigh { get; set; }
        public uint FileIndexLow { get; set; }
        public uint CreationTimeHigh { get; set; }
        public uint CreationTimeLow { get; set; }
    }
    // Snapshot only identities of directories created by this owner. The
    // handles remain open while their durable evidence is written.
    public OwnedDirectory[] CreatedBelow(string selectedOutputRoot) {
        string root=Path.GetFullPath(selectedOutputRoot).TrimEnd('\\');
        string prefix=root+"\\";
        var result=new List<OwnedDirectory>();
        foreach(var item in handles) {
            if(!item.Item2||!item.Item4.StartsWith(prefix,StringComparison.OrdinalIgnoreCase))continue;
            VideoLibraryDiskSpace.FileInformation info;
            if(!VideoLibraryDiskSpace.GetFileInformationByHandle(item.Item1,out info)||(info.attributes&0x410)!=0x10||
               (info.indexHigh==0&&info.indexLow==0))throw new IOException("Created output folder identity is unavailable.");
            result.Add(new OwnedDirectory{Path=item.Item4,VolumeSerial=info.volume,FileIndexHigh=info.indexHigh,FileIndexLow=info.indexLow,
                CreationTimeHigh=info.creationHigh,CreationTimeLow=info.creationLow});
        }
        return result.ToArray();
    }
    private static string NativeRecordPath(string path) {
        string full=Path.GetFullPath(path);
        return full.StartsWith(@"\\",StringComparison.Ordinal)?@"\\?\UNC\"+full.Substring(2):@"\\?\"+full;
    }
    // Remember the exact verified immutable evidence object without retaining
    // another handle for every directory throughout a large batch.
    public void RememberRecord(string directoryPath,string recordPath,string expectedHash) {
        if(!handles.Exists(item=>item.Item2&&String.Equals(item.Item4,directoryPath,StringComparison.OrdinalIgnoreCase)))
            throw new IOException("Ownership evidence does not identify a directory created by this operation.");
        var handle=Open(NativeRecordPath(recordPath),0x80000000,1,IntPtr.Zero,3,0x00200000,IntPtr.Zero);
        if(handle.IsInvalid){int error=Marshal.GetLastWin32Error();handle.Dispose();throw new System.ComponentModel.Win32Exception(error);}
        using(var stream=new FileStream(handle,FileAccess.Read)) {
            VideoLibraryDiskSpace.FileInformation info;
            if(!VideoLibraryDiskSpace.GetFileInformationByHandle(handle,out info)||(info.attributes&0x410)!=0||info.links!=1||
               (info.indexHigh==0&&info.indexLow==0)||stream.Length>65536)throw new IOException("Ownership evidence is not an ordinary record.");
            string hash=Convert.ToHexString(SHA256.HashData(stream));
            if(!String.Equals(hash,expectedHash,StringComparison.OrdinalIgnoreCase))throw new IOException("Ownership evidence changed before it could be recorded.");
            evidence.Add(directoryPath,new RecordedEvidence{Path=recordPath,Hash=hash,Volume=info.volume,High=info.indexHigh,Low=info.indexLow,
                CreatedHigh=info.creationHigh,CreatedLow=info.creationLow});
        }
    }
    private static bool RetireEvidence(RecordedEvidence record) {
        try {
            using(var pins=VideoLibraryProjectedDirectory.Create(Path.GetDirectoryName(record.Path))) {
                if(!pins.FullyExisting)return false;
                var handle=Open(NativeRecordPath(record.Path),0x80010000,1,IntPtr.Zero,3,0x00200000,IntPtr.Zero);
                if(handle.IsInvalid){handle.Dispose();return false;}
                using(var stream=new FileStream(handle,FileAccess.Read)) {
                    VideoLibraryDiskSpace.FileInformation info;
                    if(!VideoLibraryDiskSpace.GetFileInformationByHandle(handle,out info)||(info.attributes&0x410)!=0||info.links!=1||
                       info.volume!=record.Volume||info.indexHigh!=record.High||info.indexLow!=record.Low||
                       info.creationHigh!=record.CreatedHigh||info.creationLow!=record.CreatedLow||stream.Length>65536)return false;
                    if(!String.Equals(Convert.ToHexString(SHA256.HashData(stream)),record.Hash,StringComparison.OrdinalIgnoreCase))return false;
                    var disposition=new VideoLibraryDiskSpace.FileDisposition{DeleteFile=true};
                    return VideoLibraryDiskSpace.SetFileInformationByHandle(handle,4,ref disposition,1);
                }
            }
        }catch{return false;}
    }
    public static void Cleanup(IEnumerable<IDisposable> owners){
        var all=new List<Tuple<SafeFileHandle,bool,int,string,RecordedEvidence>>();
        foreach(var owner in owners){var directories=owner as VideoLibraryOutputDirectories;if(directories!=null){
            foreach(var item in directories.handles) {
                RecordedEvidence record;directories.evidence.TryGetValue(item.Item4,out record);
                all.Add(Tuple.Create(item.Item1,item.Item2 && item.Item4.StartsWith(directories.cleanupPrefix,StringComparison.OrdinalIgnoreCase),item.Item3,item.Item4,record));
            }
            directories.handles.Clear();directories.evidence.Clear();}}
        all.Sort((a,b)=>b.Item3.CompareTo(a.Item3));
        foreach(var item in all){
            bool removed=false;
            try {if(item.Item2){var disposition=new VideoLibraryDiskSpace.FileDisposition{DeleteFile=true};removed=VideoLibraryDiskSpace.SetFileInformationByHandle(item.Item1,4,ref disposition,1);}}
            finally{item.Item1.Dispose();}
            if(removed&&item.Item5!=null&&!RetireEvidence(item.Item5))Interlocked.Increment(ref evidenceRetirementFailures);
        }
    }
    public void Dispose(){Cleanup(new IDisposable[]{this});}
    public bool OwnsCreatedDirectories { get { return handles.Exists(item=>item.Item2); } }
    public void ReleaseExistingDirectories() {
        for(int i=handles.Count-1;i>=0;i--) if(!handles[i].Item2) {
            handles[i].Item1.Dispose();handles.RemoveAt(i);
        }
    }
}
public sealed class VideoLibraryBoundedCapture {
    private long total, microseconds;
    public long TotalBytes { get { return Interlocked.Read(ref total); } }
    public long Microseconds { get { return Interlocked.Read(ref microseconds); } }
    public Task Completion { get; private set; }
    public static VideoLibraryBoundedCapture Start(Stream input, Stream output, int limit, bool tail) {
        return Start(input, output, limit, tail, false);
    }
    public static VideoLibraryBoundedCapture Start(Stream input, Stream output, int limit, bool tail, bool progress) {
        var value = new VideoLibraryBoundedCapture();
        value.Completion = value.Drain(input, output, limit, tail, progress);
        return value;
    }
    private async Task Drain(Stream input, Stream output, int limit, bool tail, bool progress) {
        byte[] block = new byte[8192], ring = tail ? new byte[limit] : null;
        byte[] line = progress ? new byte[4096] : null; int lineLength=0; bool overlong=false;
        int position = 0, buffered = 0;
        long written = 0;
        try {
            int count;
            while ((count = await input.ReadAsync(block, 0, block.Length).ConfigureAwait(false)) != 0) {
                Interlocked.Add(ref total, count);
                if (progress) {
                    for (int index=0; index<count; index++) {
                        byte current=block[index];
                        if (current == 10) {
                            if (!overlong) {
                                string text=Encoding.UTF8.GetString(line,0,lineLength).Trim();
                                long value;
                                if (text.StartsWith("out_time_us=",StringComparison.Ordinal) && long.TryParse(text.Substring(12),out value) && value>=0 && value>Interlocked.Read(ref microseconds))
                                    Interlocked.Exchange(ref microseconds,value);
                            }
                            lineLength=0; overlong=false;
                        } else if (lineLength<line.Length) { line[lineLength++]=current; } else { overlong=true; }
                    }
                }
                if (tail) {
                    int first = Math.Min(count, limit - position);
                    Buffer.BlockCopy(block, 0, ring, position, first);
                    if (first < count) Buffer.BlockCopy(block, first, ring, 0, count - first);
                    position = (position + count) % limit;
                    buffered = Math.Min(limit, buffered + count);
                } else {
                    int keep = (int)Math.Min(count, Math.Max(0L, limit - written));
                    if (keep != 0) { await output.WriteAsync(block, 0, keep).ConfigureAwait(false); written += keep; }
                }
            }
        } finally {
            if (tail && buffered != 0) {
                int start = buffered == limit ? position : 0;
                int first = Math.Min(buffered, limit - start);
                await output.WriteAsync(ring, start, first).ConfigureAwait(false);
                if (first < buffered) await output.WriteAsync(ring, 0, buffered - first).ConfigureAwait(false);
            }
            await output.FlushAsync().ConfigureAwait(false);
        }
    }
}
public sealed class VideoLibraryActivity {
    private long lastMilliseconds, mediaTime, idle;
    private ulong lastCpu, lastBytes;
    private bool draining, sampling, wasPaused;
    // A single clock belongs to one owned job. Small repeated progress writes
    // with unchanged media time are not proof of work. Count cumulative changes.
    public bool Stalled(long milliseconds, long microseconds, bool exited, bool paused, bool sampled, ulong cpu, ulong bytes) {
        long elapsed = milliseconds - lastMilliseconds;
        lastMilliseconds = milliseconds;
        bool productive = sampled && (!sampling || cpu >= lastCpu + 1000000UL || bytes >= lastBytes + 524288UL);
        if (paused || wasPaused || elapsed > 5000 || elapsed < 0 || draining != exited || microseconds > mediaTime || productive) {
            idle = 0;
            draining = exited; mediaTime = microseconds;
            sampling = sampled; lastCpu = cpu; lastBytes = bytes;
        } else {
            idle += elapsed;
        }
        wasPaused = paused;
        return idle >= (exited ? 30000L : 300000L);
    }
}
public sealed class VideoLibraryProbe : IDisposable {
    private IntPtr process, job;
    private readonly VideoLibraryActivity activity = new VideoLibraryActivity();
    // JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION includes all workers
    // started by a launcher, unlike counters on the initial process alone.
    [StructLayout(LayoutKind.Sequential)] private struct Accounting {
        public ulong user, kernel, periodUser, periodKernel;
        public uint faults, total, active, terminated;
        public ulong readOps, writeOps, otherOps, readBytes, writeBytes, otherBytes;
    }
    [DllImport("kernel32.dll")] private static extern bool QueryInformationJobObject(IntPtr job, int kind, out Accounting stats, uint size, IntPtr returned);
    public bool Stalled(long milliseconds, bool paused) {
        Accounting stats;
        bool ok = QueryInformationJobObject(job, 8, out stats, (uint)Marshal.SizeOf(typeof(Accounting)), IntPtr.Zero);
        return activity.Stalled(milliseconds, Output.Microseconds, HasExited, paused, ok,
            stats.user + stats.kernel, stats.readBytes + stats.writeBytes);
    }
    private Stream stdout, stderr, stdoutLog, stderrLog;
    private bool disposed;
    public VideoLibraryBoundedCapture Output { get; private set; }
    public VideoLibraryBoundedCapture Diagnostic { get; private set; }
    [StructLayout(LayoutKind.Sequential)] private struct Security { public int size; public IntPtr descriptor; [MarshalAs(UnmanagedType.Bool)] public bool inherit; }
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)] private struct Startup {
        public int size; public string reserved, desktop, title;
        public int x, y, width, height, columns, rows, fill, flags;
        public short show, reservedBytes; public IntPtr reservedData, input, output, error;
    }
    [StructLayout(LayoutKind.Sequential)] private struct StartupEx { public Startup startup; public IntPtr attributes; }
    [StructLayout(LayoutKind.Sequential)] private struct ProcessInfo { public IntPtr process, thread; public uint id, threadId; }
    [StructLayout(LayoutKind.Sequential)] private struct BasicLimits {
        public long processTime, jobTime; public uint flags; public UIntPtr minimum, maximum;
        public uint processes; public UIntPtr affinity; public uint priority, scheduling;
    }
    [StructLayout(LayoutKind.Sequential)] private struct Limits {
        public BasicLimits basic; public ulong readOps, writeOps, otherOps, readBytes, writeBytes, otherBytes;
        public UIntPtr processMemory, jobMemory, peakProcessMemory, peakJobMemory;
    }
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool CreatePipe(out IntPtr read, out IntPtr write, ref Security security, int size);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool SetHandleInformation(IntPtr handle, uint mask, uint flags);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] private static extern IntPtr CreateFileW(string name, uint access, uint share, ref Security security, uint creation, uint flags, IntPtr template);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] private static extern bool CreateProcessW(string application, StringBuilder line, IntPtr processSecurity, IntPtr threadSecurity, bool inherit, uint flags, IntPtr environment, string directory, ref StartupEx startup, out ProcessInfo info);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool InitializeProcThreadAttributeList(IntPtr list, uint count, uint flags, ref IntPtr size);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool UpdateProcThreadAttribute(IntPtr list, uint flags, IntPtr attribute, IntPtr value, IntPtr size, IntPtr previous, IntPtr returned);
    [DllImport("kernel32.dll")] private static extern void DeleteProcThreadAttributeList(IntPtr list);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] private static extern IntPtr CreateJobObjectW(IntPtr security, string name);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool SetInformationJobObject(IntPtr job, int kind, ref Limits limits, uint size);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool SetPriorityClass(IntPtr process, uint priority);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern uint ResumeThread(IntPtr thread);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool TerminateJobObject(IntPtr job, uint code);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool TerminateProcess(IntPtr process, uint code);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool GetExitCodeProcess(IntPtr process, out uint code);
    [DllImport("kernel32.dll")] private static extern bool CloseHandle(IntPtr handle);
    private static void Check(bool value) { if (!value) throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error()); }
    private static string Quote(string value) {
        var text = new StringBuilder("\""); int slashes = 0;
        foreach (char c in value) {
            if (c == '\\') { slashes++; continue; }
            if (c == '"') { text.Append('\\', slashes * 2 + 1); text.Append('"'); }
            else { text.Append('\\', slashes); text.Append(c); }
            slashes = 0;
        }
        text.Append('\\', slashes * 2); return text.Append('"').ToString();
    }
    public static VideoLibraryProbe Start(string executable, string[] arguments, string directory, string outputPath, string diagnosticPath) {
        return StartInternal(executable,arguments,directory,outputPath,diagnosticPath,false);
    }
    public static VideoLibraryProbe StartTool(string executable, string[] arguments, string directory, string outputPath, string diagnosticPath) {
        return StartInternal(executable,arguments,directory,outputPath,diagnosticPath,true);
    }
    private static VideoLibraryProbe StartInternal(string executable, string[] arguments, string directory, string outputPath, string diagnosticPath, bool progress) {
        var value = new VideoLibraryProbe();
        IntPtr outRead=IntPtr.Zero, outWrite=IntPtr.Zero, errRead=IntPtr.Zero, errWrite=IntPtr.Zero, input=IntPtr.Zero;
        IntPtr attributes=IntPtr.Zero, inheritedHandles=IntPtr.Zero; bool attributesReady=false;
        ProcessInfo info = new ProcessInfo();
        try {
            var security = new Security { size=Marshal.SizeOf(typeof(Security)), inherit=true };
            Check(CreatePipe(out outRead, out outWrite, ref security, 0));
            Check(CreatePipe(out errRead, out errWrite, ref security, 0));
            Check(SetHandleInformation(outRead, 1, 0)); Check(SetHandleInformation(errRead, 1, 0));
            input=CreateFileW("NUL", 0x80000000, 3, ref security, 3, 0, IntPtr.Zero);
            Check(input != new IntPtr(-1));
            value.job=CreateJobObjectW(IntPtr.Zero, null); Check(value.job != IntPtr.Zero);
            var limits=new Limits { basic=new BasicLimits { flags=0x2000 } };
            Check(SetInformationJobObject(value.job, 9, ref limits, (uint)Marshal.SizeOf(typeof(Limits))));
            IntPtr attributeBytes=IntPtr.Zero;
            InitializeProcThreadAttributeList(IntPtr.Zero, 1, 0, ref attributeBytes);
            Check(attributeBytes != IntPtr.Zero);
            attributes=Marshal.AllocHGlobal(attributeBytes);
            Check(InitializeProcThreadAttributeList(attributes, 1, 0, ref attributeBytes)); attributesReady=true;
            inheritedHandles=Marshal.AllocHGlobal(IntPtr.Size*3);
            Marshal.WriteIntPtr(inheritedHandles, 0, input); Marshal.WriteIntPtr(inheritedHandles, IntPtr.Size, outWrite); Marshal.WriteIntPtr(inheritedHandles, IntPtr.Size*2, errWrite);
            Check(UpdateProcThreadAttribute(attributes, 0, new IntPtr(0x20002), inheritedHandles, new IntPtr(IntPtr.Size*3), IntPtr.Zero, IntPtr.Zero));
            var startup=new StartupEx { attributes=attributes, startup=new Startup { size=Marshal.SizeOf(typeof(StartupEx)), flags=0x100, input=input, output=outWrite, error=errWrite } };
            var command=new StringBuilder(Quote(executable));
            foreach (string argument in arguments) command.Append(' ').Append(Quote(argument));
            Check(CreateProcessW(executable, command, IntPtr.Zero, IntPtr.Zero, true, 0x08080004, IntPtr.Zero, directory, ref startup, out info));
            value.process=info.process;
            Check(AssignProcessToJobObject(value.job, value.process));
            SetPriorityClass(value.process, 0x4000);
            value.stdout=new FileStream(new SafeFileHandle(outRead, true), FileAccess.Read, 8192, false); outRead=IntPtr.Zero;
            value.stderr=new FileStream(new SafeFileHandle(errRead, true), FileAccess.Read, 8192, false); errRead=IntPtr.Zero;
            value.stdoutLog=new FileStream(outputPath, FileMode.Create, FileAccess.Write, FileShare.Read);
            value.stderrLog=new FileStream(diagnosticPath, FileMode.Create, FileAccess.Write, FileShare.Read);
            value.Output=VideoLibraryBoundedCapture.Start(value.stdout, value.stdoutLog, progress ? 4*1024*1024 : 32*1024*1024, progress, progress);
            value.Diagnostic=VideoLibraryBoundedCapture.Start(value.stderr, value.stderrLog, 64*1024, true);
            Check(ResumeThread(info.thread) != uint.MaxValue);
            return value;
        } catch { value.Dispose(); throw; }
        finally {
            if (attributesReady) DeleteProcThreadAttributeList(attributes);
            if (attributes != IntPtr.Zero) Marshal.FreeHGlobal(attributes);
            if (inheritedHandles != IntPtr.Zero) Marshal.FreeHGlobal(inheritedHandles);
            foreach (IntPtr handle in new IntPtr[]{outRead,outWrite,errRead,errWrite,input,info.thread})
                if (handle != IntPtr.Zero && handle != new IntPtr(-1)) CloseHandle(handle);
        }
    }
    public bool HasExited { get { return WaitForSingleObject(process, 0) == 0; } }
    public bool PipesFinished { get { return Output.Completion.IsCompleted && Diagnostic.Completion.IsCompleted; } }
    public int ExitCode { get { uint code; Check(GetExitCodeProcess(process, out code)); return unchecked((int)code); } }
    public void Complete() {
        Output.Completion.GetAwaiter().GetResult(); Diagnostic.Completion.GetAwaiter().GetResult();
        stdoutLog.Dispose(); stderrLog.Dispose();
    }
    public void Dispose() {
        if (disposed) return; disposed=true;
        if (job != IntPtr.Zero) TerminateJobObject(job, 1);
        if (process != IntPtr.Zero) { TerminateProcess(process, 1); WaitForSingleObject(process, 10000); }
        if (Output != null && Diagnostic != null) {
            try { Task.WaitAll(new Task[]{Output.Completion,Diagnostic.Completion},10000); } catch { }
        }
        foreach (Stream stream in new Stream[]{stdout,stderr,stdoutLog,stderrLog}) if (stream != null) stream.Dispose();
        if (process != IntPtr.Zero) CloseHandle(process);
        if (job != IntPtr.Zero) CloseHandle(job);
    }
}
'@
}

function Write-Log([string] $Message, [string] $Level = 'INFO') {
    $line = '{0} [{1}] {2}' -f [DateTime]::Now.ToString('yyyy-MM-dd HH:mm:ss', [Globalization.CultureInfo]::InvariantCulture), $Level, $Message
    Write-Host $line
    if ($script:LogPath) { [IO.File]::AppendAllText($script:LogPath, $line + [Environment]::NewLine, [Text.UTF8Encoding]::new($false)) }
}

function Write-ProgressEvent([string] $Event, [hashtable] $Details = @{}) {
    if (-not $script:ProgressPath) { return }
    $script:ProgressSequence++
    $record = [ordered]@{ Language = 'en-GB'; TimestampUtc = [DateTime]::UtcNow.ToString('o'); Event = $Event;
        ProgressVersion = 2; ProgressSequence = $script:ProgressSequence; CpuBudgetRevision = $script:CpuBudgetRevision }
    if ($script:Batch) { $record['BatchId'] = $script:Batch.Id; $record['BatchFileCount'] = $script:Batch.Jobs.Count; $record['Directory'] = $script:Batch.Directory }
    $record['Phase'] = $script:CurrentPhase
    if ($script:CurrentTransactionTimer) {
        $record['ActiveElapsedSeconds'] = [Math]::Max(0.0, $script:CurrentTransactionTimer.Elapsed.TotalSeconds - ($script:PausedSeconds - $script:TransactionPauseStart))
    }
    foreach ($key in $Details.Keys) { $record[$key] = $Details[$key] }
    [IO.File]::AppendAllText($script:ProgressPath, ($record | ConvertTo-Json -Depth 6 -Compress) + [Environment]::NewLine, [Text.UTF8Encoding]::new($false))
}

function New-MeasuredEta {
    return @{ FirstElapsed = -1.0; FirstDone = 0.0; LastElapsed = 0.0; LastDone = 0.0;
        LastAdvance = 0.0; Advances = 0; Total = 0.0; Samples = [Collections.Generic.List[object]]::new() }
}

function Measure-RemainingTime([hashtable] $State, [double] $Elapsed, [double] $Done, [double] $Total) {
    # Elapsed is active phase time. A new phase must use a new state.
    if (-not [double]::IsFinite($Elapsed) -or -not [double]::IsFinite($Done) -or -not [double]::IsFinite($Total) -or
            $Elapsed -lt 0 -or $Done -lt 0 -or $Total -le 0) { return $null }
    $Done = [Math]::Min($Done, $Total)
    if ($State.FirstElapsed -lt 0) {
        $State.FirstElapsed = $Elapsed; $State.FirstDone = $Done; $State.LastAdvance = $Elapsed; $State.Total = $Total
        $State.Samples.Add(@{ Elapsed = $Elapsed; Done = $Done })
    }
    if ($Elapsed -lt $State.LastElapsed -or $Done -lt $State.LastDone -or $Total -ne $State.Total) { return $null }
    if ($Done -gt $State.LastDone) { $State.Advances++; $State.LastAdvance = $Elapsed }
    $State.LastElapsed = $Elapsed; $State.LastDone = $Done
    if ($Elapsed - [double]$State.Samples[$State.Samples.Count - 1].Elapsed -ge 0.25) {
        $State.Samples.Add(@{ Elapsed = $Elapsed; Done = $Done })
    }
    while ($State.Samples.Count -gt 2 -and $Elapsed - [double]$State.Samples[1].Elapsed -ge 30.0) { $State.Samples.RemoveAt(0) }
    $age = $Elapsed - $State.FirstElapsed
    if ($age -lt 15.0 -or $State.Advances -lt 4 -or $Elapsed - $State.LastAdvance -ge 15.0) { return $null }
    $recent = $State.Samples[0]
    $overallRate = ($Done - $State.FirstDone) / $age
    $recentRate = ($Done - $recent.Done) / ($Elapsed - $recent.Elapsed)
    if (-not [double]::IsFinite($overallRate) -or -not [double]::IsFinite($recentRate) -or $overallRate -le 0 -or $recentRate -le 0) { return $null }
    $overallCost = 1.0 / $overallRate; $recentCost = 1.0 / $recentRate
    $weight = if ($recentCost -gt $overallCost) { 0.85 } else { 0.65 }
    $cost = $weight * $recentCost + (1.0 - $weight) * $overallCost
    $variation = [Math]::Max($recentCost / $overallCost, $overallCost / $recentCost)
    $confidence = if ($age -ge 90 -and $variation -le 1.15) { 'High' } elseif ($age -ge 45 -and $variation -le 1.4) { 'Moderate' } else { 'Low' }
    $margin = if ($confidence -eq 'High') { 0.1 } elseif ($confidence -eq 'Moderate') { 0.2 } else { 0.35 }
    $remaining = $Total - $Done
    if ($remaining -le 0) { return $null }
    $seconds = $remaining * $cost
    $lower = $remaining * [Math]::Min($recentCost, $overallCost) * (1.0 - $margin)
    $upper = $remaining * [Math]::Max($recentCost, $overallCost) * (1.0 + $margin)
    if (-not [double]::IsFinite($seconds) -or -not [double]::IsFinite($upper) -or $upper -gt [int]::MaxValue) { return $null }
    return @{ Seconds = [Math]::Ceiling($seconds); Lower = $lower; Upper = $upper; Rate = 1.0 / $cost; Confidence = $confidence }
}

function Get-ProgressPhaseLabel([string] $Phase, [string] $RateKey) {
    if ($Phase -eq 'Restore') { return 'Restoration' }
    if ($RateKey -eq 'Analysis') { return 'Encoding analysis pass' }
    if ($RateKey -in 'Hash', 'Decode') { return 'Verification' }
    switch ($Phase) { 'Stage' { 'Staging' }; 'Move' { 'Original transfer' }; 'Encode' { 'Encoding' }; 'Publish' { 'Return' }; default { 'Processing' } }
}

function Get-BatchSecondsRemaining([switch] $CurrentFileOnly, [switch] $AsDetails) {
    $seconds = 0.0; $unknown = [Collections.Generic.List[string]]::new()
    if (-not $script:Batch) { $unknown.Add('Processing') }
    else {
        foreach ($job in $script:Batch.Jobs) {
            if ($CurrentFileOnly -and $job -ne $script:CurrentJob) { continue }
            if ($job.Skipped -and -not $script:Restoring) { continue }
            $inputBytes = [double]$job.file.Length
            $outputBytes = if ($job.journal -and $job.journal['OutputLength']) { [double]$job.journal['OutputLength'] }
                elseif ($job -eq $script:CurrentJob -and $script:ActiveProgress -and $script:ActiveProgress['WorkKey'] -eq 'Encode|Hash' -and $script:ActiveProgress['Total'] -gt 0) { [double]$script:ActiveProgress.Total }
                elseif ($job.Promotion) { [double]$job.Promotion['OutputLength'] } else { $inputBytes }
            $needs = @{}
            if ($script:Restoring -or $script:CurrentPhase -eq 'Restore') {
                if (-not $job.journal -or -not $job.journal['LocalOriginalOnly']) { continue }
                $needs['Restore|Copy'] = $inputBytes; $needs['Restore|Hash'] = 4 * $inputBytes
            }
            elseif ($job.PublishedExisting) {
                if (-not $job.PublishDone) { $needs['Publish|Hash'] = $outputBytes }
            }
            else {
                if (-not $job.StageDone -and -not $job.ReuseInput) { $needs['Stage|Copy'] = $inputBytes; $needs['Stage|Hash'] = $inputBytes }
                if (-not $job.StageDone -and $job.Promotion) {
                    $needs['Stage|Copy'] = [double]$needs['Stage|Copy'] + [double]$job.Promotion['OutputLength']
                    $needs['Stage|Hash'] = [double]$needs['Stage|Hash'] + [double]$job.Promotion['OutputLength']
                }
                if ($job.Mode -eq 'Move' -and -not $job.MoveDone) { $needs['Move|Hash'] = 2 * $inputBytes }
                if (-not $job.EncodeDone -and -not $job.ReuseOutput) {
                    if ($job.Duration -gt 0) { $needs['Encode|Encode'] = [double]$job.Duration; $needs['Encode|Decode'] = [double]$job.Duration; if($script:Advanced.multipass){$needs['Encode|Analysis']=[double]$job.Duration} }
                    else { $unknown.Add('Encoding duration') }
                    $needs['Encode|Hash'] = $outputBytes
                }
                if (-not $job.PublishDone) {
                    $needs['Publish|Copy'] = $outputBytes
                    $needs['Publish|Hash'] = 2 * $outputBytes + $(if ($job.Mode -eq 'Replace') { 2 * $inputBytes } else { $inputBytes })
                }
            }
            if ($job -eq $script:CurrentJob -and $script:ActiveProgress -and $script:ActiveProgress['WorkKey']) {
                $activeKey = [string]$script:ActiveProgress.WorkKey
                $completedActive = if ($job['ProgressWorkDone'] -is [hashtable]) { [double]$job.ProgressWorkDone[$activeKey] } else { 0.0 }
                $activeTotal = if ($script:ActiveProgress['RecordedComplete']) { 0.0 } else { [double]$script:ActiveProgress.Total }
                # Optional extra verification passes have real work too. Account
                # for the active pass even when it exceeds the initial budget.
                $needs[$activeKey] = [Math]::Max([double]$needs[$activeKey], $completedActive + $activeTotal)
            }
            foreach ($key in $needs.Keys) {
                $parts = $key.Split('|'); $rateKey = $parts[1]
                $completed = if ($job['ProgressWorkDone'] -is [hashtable]) { [double]$job.ProgressWorkDone[$key] } else { 0.0 }
                $needed = [Math]::Max(0.0, [double]$needs[$key] - $completed)
                $isActive = $job -eq $script:CurrentJob -and $script:ActiveProgress -and $script:ActiveProgress['WorkKey'] -eq $key
                if ($isActive -and -not $script:ActiveProgress['RecordedComplete']) { $needed = [Math]::Max(0.0, $needed - [double]$script:ActiveProgress.Done) }
                if ($needed -le 0) { continue }
                # A source read, local verification and NAS return are not
                # interchangeable throughput observations. Legacy rate keys
                # remain available to older diagnostics, never future budgets.
                if (($isActive -and -not $script:ActiveProgress.Ready) -or -not $script:Rates.ContainsKey($key) -or
                        -not [double]::IsFinite([double]$script:Rates[$key]) -or $script:Rates[$key] -le 0) {
                    $label = Get-ProgressPhaseLabel $parts[0] $rateKey
                    if (-not $unknown.Contains($label)) { $unknown.Add($label) }
                }
                else { $seconds += $needed / $script:Rates[$key] }
            }
        }
        if (-not $CurrentFileOnly -and -not $script:Restoring -and $script:CurrentPhase -ne 'Restore' -and $script:QueuedBytesRemaining -gt 0) {
            $observedBytes = $script:ObservedInputBytes - $script:ObservedBytesAtBudgetChange
            $observedSeconds = $script:ObservedProcessingSeconds - $script:ObservedSecondsAtBudgetChange
            if ($observedBytes -le 0 -or $observedSeconds -le 0) { $unknown.Add('Queued videos') }
            else {
                $cost = [Math]::Max($observedSeconds / $observedBytes, $script:RecentProcessingCost)
                if ($script:CurrentJob -and $script:CurrentJob.file.Length -gt 0 -and $script:CurrentTransactionTimer) {
                    $elapsed = [Math]::Max(0.0, $script:CurrentTransactionTimer.Elapsed.TotalSeconds - ($script:PausedSeconds - $script:TransactionPauseStart))
                    $cost = [Math]::Max($cost, $elapsed / $script:CurrentJob.file.Length)
                }
                $seconds += $script:QueuedBytesRemaining * $cost
            }
        }
    }
    $valid = [double]::IsFinite($seconds) -and $seconds -ge 0 -and $seconds -lt [int]::MaxValue
    $result = @{ Seconds = $(if ($unknown.Count -eq 0 -and $valid) { [int][Math]::Ceiling($seconds) } else { $null });
        KnownSeconds = $(if ($valid) { [int][Math]::Ceiling($seconds) } else { $null }); UnknownPhases = @($unknown.ToArray()) }
    if ($AsDetails) { return $result }
    if ($null -eq $result.Seconds) { return -1 }
    return $result.Seconds
}

$script:ActiveProgress = $null

function Update-WorkProgress([string] $Operation, [double] $Done, [double] $Total, [double] $Elapsed, [string] $Unit, [string] $RateKey, [switch] $Complete) {
    if ($Total -le 0 -or -not [double]::IsFinite($Total) -or -not [double]::IsFinite($Done) -or -not [double]::IsFinite($Elapsed)) { return }
    $Done = [Math]::Max(0.0, [Math]::Min($Total, $Done))
    $percent = if ($Complete) { 100 } else { [int][Math]::Min(99.0, [Math]::Floor(100 * $Done / $Total)) }
    $sourceKey = if ($script:CurrentJob) { [string]$script:CurrentJob.Path } else { '' }
    $stateKey = $sourceKey + '|' + $script:CurrentPhase + '|' + $Operation + '|' + $RateKey
    $workKey = $script:CurrentPhase + '|' + $RateKey
    $etaData = if ($script:EtaState -is [hashtable]) { $script:EtaState['Data'] } else { $null }
    if ($etaData -isnot [hashtable] -or $script:EtaState['Key'] -ne $stateKey -or $Elapsed -lt $etaData.LastElapsed -or $Done -lt $etaData.LastDone -or
            ($etaData.FirstElapsed -ge 0 -and $Total -ne $etaData.Total)) {
        $script:ProgressOperationSerial++
        $script:EtaState = @{ Key = $stateKey; Data = (New-MeasuredEta); Step = ($script:CurrentPhase + '|' + $RateKey + '|' + $Operation + '|' + $script:ProgressOperationSerial);
            BudgetInterrupted = [bool]($script:ActiveProgress -and $script:ActiveProgress['BudgetInterrupted'] -and $script:ActiveProgress['WorkKey'] -eq $workKey) }
    }
    $step = $script:EtaState.Step
    $measured = Measure-RemainingTime $script:EtaState.Data $Elapsed $Done $Total
    $remaining = $null
    if ($measured) {
        $script:Rates[$workKey] = $measured.Rate; $script:Rates[$RateKey] = $measured.Rate; $remaining = [int]$measured.Seconds
        [void]$script:CpuRateWarmup.Remove($RateKey)
    }
    if ($Complete -and $Elapsed -gt 0 -and $Done -gt 0 -and -not $script:CpuRateWarmup.ContainsKey($RateKey)) {
        $data = $script:EtaState.Data
        $freshDelta = $Elapsed -gt $data.FirstElapsed -and $Done -gt $data.FirstDone
        # An interrupted operation's whole elapsed time spans CPU budgets.
        # Its final chunk alone cannot re-establish the old aggregate rate.
        if ($freshDelta -or -not $script:EtaState.BudgetInterrupted) {
            $rate = if ($freshDelta) { ($Done - $data.FirstDone) / ($Elapsed - $data.FirstElapsed) } else { $Done / $Elapsed }
            if ([double]::IsFinite($rate) -and $rate -gt 0) {
                if ($script:Rates.ContainsKey($workKey)) { $rate = [Math]::Min($rate, 0.65 * $rate + 0.35 * $script:Rates[$workKey]) }
                $script:Rates[$workKey] = $rate; $script:Rates[$RateKey] = $rate
            }
        }
    }
    if ($Complete) { $remaining = 0 }
    if ($script:CurrentJob -and $Complete) {
        if ($script:CurrentJob['ProgressWorkDone'] -isnot [hashtable]) { $script:CurrentJob['ProgressWorkDone'] = @{} }
        $script:CurrentJob.ProgressWorkDone[$workKey] = [double]$script:CurrentJob.ProgressWorkDone[$workKey] + $Done
    }
    $script:ActiveProgress = @{ RateKey = $RateKey; WorkKey = $workKey; Done = $Done; Total = $Total; RecordedComplete = [bool]$Complete; Ready = [bool]($measured -or $Complete) }
    $now = [DateTime]::UtcNow
    if (-not $Complete -and ($now - $script:ProgressLastWrite).TotalSeconds -lt 0.5) { return }
    $script:ProgressLastWrite = $now
    $fileEstimate = Get-BatchSecondsRemaining -CurrentFileOnly -AsDetails
    $batchEstimate = Get-BatchSecondsRemaining -AsDetails
    $activeElapsed = if ($script:CurrentTransactionTimer) { [Math]::Max(0.0, $script:CurrentTransactionTimer.Elapsed.TotalSeconds - ($script:PausedSeconds - $script:TransactionPauseStart)) } else { [Math]::Max(0.0, $Elapsed) }
    $filePercent = $null; $batchPercent = $null
    if ($null -ne $fileEstimate.Seconds -and ($activeElapsed + $fileEstimate.Seconds) -gt 0) {
        $filePercent = [Math]::Min(99.9, 100 * $activeElapsed / ($activeElapsed + $fileEstimate.Seconds))
    }
    $spent = $script:ObservedProcessingSeconds + $activeElapsed
    if ($null -ne $batchEstimate.Seconds -and ($spent + $batchEstimate.Seconds) -gt 0) {
        $batchPercent = [Math]::Min(99.9, 100 * $spent / ($spent + $batchEstimate.Seconds))
    }
    if ($script:TotalFileCount -eq 1) { $batchPercent = $filePercent; $batchEstimate = $fileEstimate }
    $stageEta = if ($null -ne $remaining) { Format-RemainingTime $remaining } else { 'estimating' }
    $jobEta = if ($null -ne $batchEstimate.Seconds) { Format-RemainingTime $batchEstimate.Seconds } else { 'remaining stages estimating' }
    if ($script:Batch) {
        Write-Progress -Id 1 -Activity 'Processing videos' -Status $jobEta -PercentComplete $(if ($null -ne $batchPercent) { [int]$batchPercent } else { -1 }) -SecondsRemaining $(if ($null -ne $batchEstimate.Seconds) { $batchEstimate.Seconds } else { -1 })
    }
    Write-Progress -Id 2 -ParentId 1 -Activity $Operation -Status ("$percent% | ETA $stageEta") -PercentComplete $percent -SecondsRemaining $(if ($null -ne $remaining) { $remaining } else { -1 })
    $operationLabel = if ($RateKey -eq 'Decode') { 'Verifying decoded video' } elseif ($RateKey -eq 'Hash') { 'Verifying media (SHA-256)' }
        elseif ($RateKey -eq 'Encode') { if ($script:CurrentJob -and $script:CurrentJob['ContainerCopy']) { 'Copying media tracks' } else { 'Encoding video' } }
        else { $Operation }
    Write-ProgressEvent 'Progress' @{ File = $(if ($script:CurrentJob) { $script:CurrentJob.Path } else { '' }); Operation = $operationLabel;
        Done = $Done; Total = $Total; Unit = $Unit; Percent = $percent; PhasePercent = $percent; ProgressStep = $step;
        ActiveElapsedSeconds = $activeElapsed; PhaseSecondsRemaining = $remaining; FilePercent = $filePercent; FileSecondsRemaining = $fileEstimate.Seconds;
        TransactionActiveSeconds = $activeElapsed; CanProjectQueuedWork = [bool]($script:CurrentJob -and $script:CurrentJob['ProcessingCpuBudgetRevision'] -eq $script:CpuBudgetRevision -and -not $script:CurrentJob['PublishedExisting'] -and -not $script:CurrentJob['ReuseOutput'] -and -not $script:CurrentJob['Promotion'] -and -not $script:CurrentJob['ContainerCopy'] -and $script:CurrentPhase -ne 'Restore');
        BatchPercent = $batchPercent; BatchSecondsRemaining = $batchEstimate.Seconds;
        PhaseEtaLowerSeconds = $(if ($measured) { $measured.Lower } else { $null }); PhaseEtaUpperSeconds = $(if ($measured) { $measured.Upper } else { $null });
        FileEtaLowerSeconds = $null; FileEtaUpperSeconds = $null; BatchEtaLowerSeconds = $null; BatchEtaUpperSeconds = $null;
        KnownRemainingSeconds = $(if ($null -ne $remaining -and $null -eq $batchEstimate.Seconds) { $remaining } else { $batchEstimate.KnownSeconds });
        UnknownRemainingPhases = $batchEstimate.UnknownPhases; EtaConfidence = $(if ($measured) { $measured.Confidence } else { $null });
        ActiveFiles = 1; CompletedFiles = $script:CompletedFileCount; TotalFiles = $script:TotalFileCount; FailedFiles = $script:Counts.Failed }
    if ($Complete) { Write-Progress -Id 2 -ParentId 1 -Activity $Operation -Completed; $script:ActiveProgress = $null; $script:EtaState = $null }
}

function Format-RemainingTime([int] $Seconds) {
    $time = [TimeSpan]::FromSeconds([Math]::Max([int]0, [int]$Seconds))
    return ('{0}d {1:00}:{2:00}:{3:00}' -f $time.Days, $time.Hours, $time.Minutes, $time.Seconds)
}

function Get-JobIdentifier([string] $Source, [string] $Target, [string] $Mode) {
    return Get-TextHash ($Source.ToUpperInvariant() + '|' + $Target.ToUpperInvariant() + '|' + $Mode)
}

function Add-CheckpointHistory([hashtable] $Journal, [string] $ExpectedId = '') {
    if ($Journal['Language'] -ne 'en-GB' -or $Journal['WorkflowVersion'] -ne 2 -or
            $Journal['State'] -notin 'Complete', 'Restored', 'Skipped' -or $Journal['LocalOriginalOnly'] -or
            $Journal['Mode'] -notin 'Keep', 'Move', 'Replace' -or
            -not [IO.Path]::IsPathFullyQualified([string]$Journal['SourcePath']) -or
            -not [IO.Path]::IsPathFullyQualified([string]$Journal['OutputPath'])) { throw 'Completed job history contains an invalid terminal record; new work is stopped.' }
    $id = Get-JobIdentifier $Journal['SourcePath'] $Journal['OutputPath'] $Journal['Mode']
    if ($ExpectedId -and $id -ine $ExpectedId) { throw 'Completed job history identity differs; new work is stopped.' }
    $updated = [DateTime]::MinValue
    if ($Journal['UpdatedUtc'] -is [DateTime]) { $updated = $Journal['UpdatedUtc'].ToUniversalTime() }
    elseif ($Journal['UpdatedUtc'] -is [DateTimeOffset]) { $updated = $Journal['UpdatedUtc'].UtcDateTime }
    elseif (-not [DateTime]::TryParse([string]$Journal['UpdatedUtc'], [Globalization.CultureInfo]::InvariantCulture,
            [Globalization.DateTimeStyles]::RoundtripKind, [ref]$updated)) { throw 'Completed job history has no valid completion time.' }
    $Journal['UpdatedUtc'] = $updated.ToUniversalTime().ToString('o',[Globalization.CultureInfo]::InvariantCulture)
    if (-not $script:ArchivedJournals.ContainsKey($id) -or
            [String]::CompareOrdinal([string]$Journal['UpdatedUtc'], [string]$script:ArchivedJournals[$id]['UpdatedUtc']) -gt 0) { $script:ArchivedJournals[$id] = $Journal }
}

function Read-CheckpointHistory {
    if (-not $CheckpointHistoryPath) { return }
    if (-not [IO.Path]::IsPathFullyQualified($CheckpointHistoryPath)) { throw 'Completed job history must use an absolute local path.' }
    $root = [IO.Path]::GetFullPath($CheckpointHistoryPath)
    if ($root.Equals($script:JobsRoot,[StringComparison]::OrdinalIgnoreCase) -or
            $root.StartsWith($script:JobsRoot.TrimEnd('\') + '\',[StringComparison]::OrdinalIgnoreCase)) { throw 'Completed job history must be outside temporary jobs.' }
    $ancestor = $root
    while ($ancestor) {
        if ([IO.Directory]::Exists($ancestor) -and ([IO.File]::GetAttributes($ancestor) -band [IO.FileAttributes]::ReparsePoint)) { throw 'Completed job history cannot use links or junctions.' }
        $parent = [IO.Path]::GetDirectoryName($ancestor.TrimEnd('\')); if ($parent -eq $ancestor) { break }; $ancestor = $parent
    }
    if (-not [IO.Directory]::Exists($root)) { return }
    $inspected = 0
    foreach ($path in [IO.Directory]::EnumerateFiles($root)) {
        if (($inspected % 32) -eq 0) { Test-RunControl }
        $inspected++; if ($inspected -gt 100000) { throw 'Too many completed job history entries.' }
        $name = [IO.Path]::GetFileName($path)
        if ($name -notmatch '^[a-fA-F0-9]{64}-[a-fA-F0-9]{64}\.json$') { continue }
        if ([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReparsePoint) { throw 'A completed job history record is a link.' }
        $stream = [IO.FileStream]::new($path,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read)
        try {
            if ($stream.Length -gt 256KB) { throw 'A completed job history record is too large.' }
            $bytes = [byte[]]::new([int]$stream.Length); [VideoLibraryDiskSpace]::ReadWholeChunk($stream, $bytes, $bytes.Length)
            if ([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes)) -ine $name.Substring(65,64)) { throw 'Completed job history failed its SHA-256 check; new work is stopped.' }
            if ($script:SelectionActive -and [VideoLibraryDiskSpace]::UnrelatedHistory($bytes, $name.Substring(0,64), $script:SelectedPaths)) { continue }
            $record = [Text.Encoding]::UTF8.GetString($bytes) | ConvertFrom-Json -AsHashtable
            Add-CheckpointHistory $record $name.Substring(0,64)
        } finally { $stream.Dispose() }
    }
    $inspected = 0
    foreach ($record in $script:ArchivedJournals.Values) {
        if (($inspected++ % 32) -eq 0) { Test-RunControl }
        Remember-CompletedOutput $record
    }
    Test-RunControl
}

function Get-SavedJournal([string] $Source, [string] $Target, [string] $Mode) {
    $id = Get-JobIdentifier $Source $Target $Mode
    $path = Join-Path (Join-Path $script:JobsRoot $id) 'job.json'
    if ([IO.File]::Exists($path)) { return [IO.File]::ReadAllText($path) | ConvertFrom-Json -AsHashtable }
    if ($script:ArchivedJournals.ContainsKey($id)) { return $script:ArchivedJournals[$id] }
    return $null
}

function Read-ExcludedPaths([string] $Path) {
    if (-not $Path) { return }
    # A read-only, non-write-sharing handle prevents the exclusion list changing
    # while it is parsed. The resulting immutable snapshot applies to this run.
    $full = [IO.Path]::GetFullPath($Path)
    if ([IO.File]::GetAttributes($full) -band [IO.FileAttributes]::ReparsePoint) { throw 'The exclusion list cannot be a reparse point.' }
    $stream = [IO.FileStream]::new($full, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    $reader = $null; $document = $null
    try {
        if ($stream.Length -gt 64MB) { throw 'The exclusion list exceeds the 64 MiB safety limit.' }
        $reader = [IO.StreamReader]::new($stream, [Text.UTF8Encoding]::new($false, $true), $false)
        $text = $reader.ReadToEnd()
        # Accept the optional UTF-8 BOM without permitting UTF-16 input.
        if ($text.Length -gt 0 -and $text[0] -eq [char]0xFEFF) { $text = $text.Substring(1) }
        $document = [Text.Json.JsonDocument]::Parse($text)
        if ($document.RootElement.ValueKind -ne [Text.Json.JsonValueKind]::Array) { throw 'The exclusion list must be a JSON array of absolute file paths.' }
        $validated = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
        foreach ($entry in $document.RootElement.EnumerateArray()) {
            if ($entry.ValueKind -ne [Text.Json.JsonValueKind]::String) { throw 'Every exclusion must be a string containing an absolute file path.' }
            $value = $entry.GetString()
            if ([string]::IsNullOrWhiteSpace($value) -or -not [IO.Path]::IsPathFullyQualified($value)) { throw 'Every exclusion must be a fully qualified absolute file path.' }
            [void]$validated.Add([IO.Path]::GetFullPath($value))
        }
        $script:ExcludedPaths = $validated
    }
    finally {
        if ($document) { $document.Dispose() }
        if ($reader) { $reader.Dispose() }
        $stream.Dispose()
    }
}

function Assert-SelectionOrdinaryPath([string] $Path, [switch] $RequireExisting) {
    $ancestor = $Path; $first = $true
    while ($ancestor) {
        $attributes = $null
        try { $attributes = [IO.File]::GetAttributes($ancestor) }
        catch [IO.FileNotFoundException] { if ($first -and $RequireExisting) { throw 'The selected file is missing or no longer available. Check its location and access.' } }
        catch [IO.DirectoryNotFoundException] { if ($first -and $RequireExisting) { throw 'The selected file is missing or no longer available. Check its location and access.' } }
        if ($null -ne $attributes) {
            if ($attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Selected paths cannot contain links or junctions.' }
            if ($first -and ($attributes -band [IO.FileAttributes]::Directory)) { throw 'Each selected entry must be an ordinary file.' }
            if (-not $first -and -not ($attributes -band [IO.FileAttributes]::Directory)) { throw 'A selected path contains a file instead of a parent directory.' }
        }
        $parent = [IO.Path]::GetDirectoryName($ancestor.TrimEnd('\'))
        if ($parent -eq $ancestor) { break }; $ancestor = $parent; $first = $false
    }
}

function Open-VideoTransactionLease([string] $Path) {
    Assert-SelectionOrdinaryPath $Path
    # CreateNew refuses active leases and unexplained existing entries without
    # opening, truncating or scheduling them for deletion. Only this newly
    # created lease is owned and released automatically on process exit.
    $lease = [IO.FileStream]::new($Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::ReadWrite,
        [IO.FileShare]::None, 4096, [IO.FileOptions]::DeleteOnClose)
    try {
        if (-not [VideoLibraryDiskSpace]::IsOrdinarySingleLink($lease)) {
            throw 'A transaction lease must be an ordinary file without additional links.'
        }
        return $lease
    }
    catch { $lease.Dispose(); throw }
}

function Open-MediaFileLease([string] $Path) {
    Assert-SelectionOrdinaryPath $Path
    $recovered = $false
    $lease = [VideoLibraryDiskSpace]::OpenMediaLease($Path, $false, [ref]$recovered)
    try {
        if ($recovered) { Write-Log "Reclaimed an interrupted EncBy lock: $Path" }
        return $lease
    }
    catch { $lease.Dispose(); throw }
}

function Clear-CompletedMediaLease([hashtable] $Journal) {
    if ($Journal['MediaLeaseVersion'] -ne 1) { return }
    $lockedPath = if ($Journal['Mode'] -eq 'Keep') { [string]$Journal['OutputPath'] } else { [string]$Journal['SourcePath'] }
    if (-not [IO.Path]::IsPathFullyQualified($lockedPath)) { return }
    $lockPath = $lockedPath + '.codex-compress.lock'
    if (-not [IO.File]::Exists($lockPath)) { return }
    try {
        Assert-SelectionOrdinaryPath $lockPath
        $recovered = $false
        $lease = [VideoLibraryDiskSpace]::OpenMediaLease($lockPath, $true, [ref]$recovered)
        if ($lease) { $lease.Dispose(); Write-Log "Released an interrupted lock for a completed video: $lockPath" }
    }
    catch { Write-Log ("Completed video's lock is in use or has unconfirmed ownership. Retained for review: $lockPath. " + $_.Exception.Message) 'WARN' }
}

function Read-SelectedPaths([string] $Path, [string] $Source, [bool] $IsDirectory) {
    if (-not $Path) { return }
    if (-not [IO.Path]::IsPathFullyQualified($Path)) { throw 'The selected list requires an absolute ordinary path.' }
    $full = [IO.Path]::GetFullPath($Path)
    Assert-SelectionOrdinaryPath $full -RequireExisting
    $stream = [IO.FileStream]::new($full, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    $reader = $null; $document = $null
    try {
        if ($stream.Length -eq 0 -or $stream.Length -gt 64MB) { throw 'The selected list must be non-empty and at most 64 MiB.' }
        $reader = [IO.StreamReader]::new($stream, [Text.UTF8Encoding]::new($false, $true), $false)
        $text = $reader.ReadToEnd()
        if ($text.Length -gt 0 -and $text[0] -eq [char]0xFEFF) { $text = $text.Substring(1) }
        $document = [Text.Json.JsonDocument]::Parse($text)
        $pathsElement = $document.RootElement
        $expectedElement = $null
        if ($pathsElement.ValueKind -eq [Text.Json.JsonValueKind]::Object) {
            if ($pathsElement.GetProperty('ManifestVersion').GetInt32() -ne 1) { throw 'Unsupported selected manifest version.' }
            $expectedElement = $pathsElement.GetProperty('ExpectedSources')
            $pathsElement = $pathsElement.GetProperty('Paths')
        }
        if ($pathsElement.ValueKind -ne [Text.Json.JsonValueKind]::Array -or $pathsElement.GetArrayLength() -eq 0) {
            throw 'The selected list must be a non-empty JSON array of absolute file paths.'
        }
        $sourceFull = [IO.Path]::GetFullPath($Source)
        $validated = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
        $ordered = [Collections.Generic.List[string]]::new()
        foreach ($entry in $pathsElement.EnumerateArray()) {
            if ($entry.ValueKind -ne [Text.Json.JsonValueKind]::String) { throw 'Each selected path must be a string.' }
            $value = $entry.GetString()
            if ([string]::IsNullOrWhiteSpace($value) -or -not [IO.Path]::IsPathFullyQualified($value)) { throw 'Each selected path must be fully qualified and absolute.' }
            $candidate = [IO.Path]::GetFullPath($value)
            if ($IsDirectory) {
                $prefix = $sourceFull.TrimEnd('\') + '\'
                if (-not $candidate.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) { throw 'A selected path lies outside the current source folder.' }
            }
            elseif (-not $candidate.Equals($sourceFull, [StringComparison]::OrdinalIgnoreCase)) { throw 'A selected path differs from the current source file.' }
            # A journalled moved file can be absent until mandatory recovery.
            # File availability and ancestor/link checks run per item at admission.
            [void][VideoLibraryProjectedDirectory]::NormalisePath($candidate)
            if ($validated.Add($candidate)) { $ordered.Add($candidate) }
        }
        if ($null -ne $expectedElement) {
            if ($expectedElement.ValueKind -ne [Text.Json.JsonValueKind]::Array) { throw 'Invalid source identity manifest.' }
            foreach ($entry in $expectedElement.EnumerateArray()) {
                $identity = $entry.GetRawText() | ConvertFrom-Json -AsHashtable
                $identityPath = [IO.Path]::GetFullPath([string]$identity['SourcePath'])
                if (-not $validated.Contains($identityPath) -or $script:ExpectedSourceStamps.ContainsKey($identityPath)) { throw 'Unexpected or duplicate source identity in manifest.' }
                $script:ExpectedSourceStamps.Add($identityPath,$identity['Stamp'])
                if (-not [string]::IsNullOrWhiteSpace([string]$identity['HoldReason'])) { $script:ExpectedSourceHolds.Add($identityPath,[string]$identity['HoldReason']) }
            }
            if ($script:ExpectedSourceStamps.Count -ne $validated.Count) { throw 'The source identity manifest is incomplete.' }
        }
        $script:SelectedPaths = $validated; $script:SelectedOrder = $ordered; $script:SelectionActive = $true
    }
    finally {
        if ($document) { $document.Dispose() }
        if ($reader) { $reader.Dispose() }
        $stream.Dispose()
    }
}

function Assert-SourceSnapshot([string] $Path, [hashtable] $Journal, [IO.FileInfo] $File) {
    $full = [IO.Path]::GetFullPath($Path)
    if (-not $script:ExpectedSourceStamps.ContainsKey($full)) { return }
    $expected = $script:ExpectedSourceStamps[$full]
    if ($null -eq $expected) {
        if ($Journal -and $Journal['Mode'] -eq 'Move' -and $Journal['MoveStatus'] -eq 'Restored' -and
                $Journal['State'] -in 'Restored', 'Skipped' -and $Journal['OriginalDeleted'] -is [bool] -and
                -not $Journal['OriginalDeleted'] -and -not $Journal['LocalOriginalOnly'] -and
                $Journal['SourcePath'] -ieq $full -and $Journal['SourceHash'] -match '^[a-fA-F0-9]{64}$' -and
                $File.Length -eq [long]$Journal['SourceLength'] -and (Get-FileHashValue $full) -eq $Journal['SourceHash']) { return }
        throw 'The saved scan has no reliable source identity for this video. Review or rescan it before retrying.'
    }
    if ([ulong]$File.Length -eq [ulong]$expected['bytes'] -and [ulong]$File.LastWriteTimeUtc.ToFileTimeUtc() -eq [ulong]$expected['written']) { return }
    if ($Journal -and $Journal['SourceHash'] -and [long]$File.Length -eq [long]$Journal['SourceLength'] -and (Get-FileHashValue $Path) -eq $Journal['SourceHash']) { return }
    throw 'The source changed since the queue was scanned. It was retained unchanged; review or rescan this video before retrying.'
}

# Reconcile the narrow publication-to-checkpoint crash window before admission.
# Only exact selected manifest entries with a terminal, matching journal qualify.
function Publish-RecoveredSelectedResults {
    $script:RecoveredSelectedPaths = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    if (-not $script:SelectionActive -or $script:ExpectedSourceStamps.Count -eq 0 -or $DryRun) { return }
    $mode = if ($MoveOriginals) { 'Move' } elseif ($ReplaceOriginal) { 'Replace' } else { 'Keep' }
    foreach ($path in $script:SelectedOrder) {
        if (-not $script:Extensions.Contains([IO.Path]::GetExtension($path)) -or $script:HeldRecoverySources.Contains($path)) { continue }
        $output = Get-VideoOutputPath $path ([bool]$ReplaceOriginal)
        $journal = Get-SavedJournal $path $output $mode
        if (-not $journal -or $journal['State'] -ne 'Complete' -or $journal['LocalOriginalOnly'] -or
                $journal['WorkflowVersion'] -ne 2 -or $journal['Language'] -ne 'en-GB' -or
                $journal['SettingsHash'] -ne $script:SettingsHash -or $journal['SourcePath'] -ine $path -or
                $journal['OutputPath'] -ine $output -or $journal['Mode'] -ne $mode) { continue }
        try {
            Assert-SelectionOrdinaryPath $output -RequireExisting
            $verified = [IO.FileStream]::new($output,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read)
            try {
                if ($verified.Length -ne [long]$journal['OutputLength'] -or
                        (Get-StreamHashValue $verified 'Verifying recovered completed output') -ne $journal['OutputHash']) {
                    throw 'The recovered output differs from its completed journal. Both locations are retained for review.'
                }
                if ($journal['OriginalDeleted'] -isnot [bool] -or $journal['OriginalDeleted'] -ne ($mode -ne 'Keep')) {
                    throw 'The journal does not confirm the expected handling of the original file.'
                }
                if ($mode -eq 'Keep') { Assert-Original $path $journal -VerifyHash }
                elseif (-not $path.Equals($output, [StringComparison]::OrdinalIgnoreCase)) {
                    # File.Exists also returns false for unreadable paths and directories.
                    try {
                        [void][IO.File]::GetAttributes($path)
                        throw 'An original is present where the journal recorded its removal. Both locations were retained.'
                    } catch [IO.FileNotFoundException] { }
                      catch [IO.DirectoryNotFoundException] { }
                }
                Add-VideoResult $journal $(if ($mode -eq 'Keep') { 'Kept' } else { 'Replaced' }) 'Recovered completed output verified; no encoding was repeated.'
                [void]$script:RecoveredSelectedPaths.Add($path)
                if (-not [IO.File]::Exists($path)) { [void]$script:RecoveredMissingSources.Add($path) }
            } finally { $verified.Dispose() }
        } catch {
            $script:Counts.Failed++
            Add-VideoResult $journal 'Failed' ('Recovered output requires review: ' + $_.Exception.Message)
            [void]$script:RecoveredSelectedPaths.Add($path)
        }
    }
}

function Get-DistinctName([string] $Path, [string] $Format) {
    $extension = [IO.Path]::GetExtension($Path).TrimStart('.').ToLowerInvariant()
    if ($Format -notin 'mp4','mkv' -or $extension -eq $Format -or $extension -notmatch '^[a-z0-9]{1,12}$') { return $null }
    return [IO.Path]::GetFileNameWithoutExtension($Path) + " ($extension).$Format"
}

function Get-VideoOutputPath([string] $Path, [bool] $Replace) {
    if ($Replace -and $Container -eq 'original') { return $Path }
    $relative = [IO.Path]::GetRelativePath($script:SourceBase, $Path)
    if ($relative -eq '..' -or $relative.StartsWith('..\') -or [IO.Path]::IsPathRooted($relative)) { throw 'Source lies outside the selected root.' }
    if ($Container -ne 'original') {
        $relative = [IO.Path]::ChangeExtension($relative, '.' + $Container)
        if ($Replace -eq [bool]$ReplaceOriginal -and $script:DistinctNames.Contains($Path)) {
            $leaf = Get-DistinctName $Path $Container
            if (-not $leaf) { throw 'Cannot establish a unique output filename.' }
            $relative = [IO.Path]::Combine([IO.Path]::GetDirectoryName($relative), $leaf)
        }
    }
    elseif ($RecoveredOriginalExtension) { $relative = [IO.Path]::ChangeExtension($relative, $RecoveredOriginalExtension) }
    if ($Replace) { return Join-Path $script:SourceBase $relative }
    $target = Join-Path $script:OutputRoot $relative
    if ($script:EffectiveOutputScope -eq 'source-root') {
        $legacy = Join-Path $script:SelectedOutputRoot $relative
        $record = Get-SavedJournal $Path $legacy 'Keep'
        # A layout upgrade never grants permission for a second lossy encode.
        # The existing journal still verifies the exact recorded source/output.
        if ($record -and $record['State'] -eq 'Complete' -and $record['SourcePath'] -ieq $Path -and $record['OutputPath'] -ieq $legacy) {
            $legacyTopology = [VideoLibraryProjectedDirectory]::Create([IO.Path]::GetDirectoryName($legacy))
            $legacyWorkTopology = $null
            try {
                $legacyWorkTopology = [VideoLibraryProjectedDirectory]::Create($script:WorkRoot)
                if ($legacyTopology.Overlaps($legacyWorkTopology)) { throw 'A recorded output overlaps job storage. Choose a separate job storage folder before continuing.' }
            } finally {
                if ($legacyWorkTopology) { $legacyWorkTopology.Dispose() }
                $legacyTopology.Dispose()
            }
            return $legacy
        }
    }
    return $target
}

function Test-ReplacementOutputPath([hashtable] $Journal) {
    if ($Journal['SourcePath'] -ieq $Journal['OutputPath']) { return $true }
    $selected = $Journal['Settings']['Container']
    $source = [string]$Journal['SourcePath']
    if ($selected -notin 'mp4','mkv') { return $false }
    if ($Journal['OutputPath'] -ieq [IO.Path]::ChangeExtension($source, '.' + $selected)) { return $true }
    $leaf = Get-DistinctName $source $selected
    return $leaf -and $Journal['OutputPath'] -ieq [IO.Path]::Combine([IO.Path]::GetDirectoryName($source), $leaf)
}

function Remember-DistinctName([hashtable] $Journal) {
    if ($Container -eq 'original' -or $Journal['State'] -notin 'Complete','Skipped' -or $Journal['LocalOriginalOnly']) { return }
    $mode = if ($MoveOriginals) { 'Move' } elseif ($ReplaceOriginal) { 'Replace' } else { 'Keep' }
    if ($Journal['Mode'] -ne $mode) { return }
    $source = [string]$Journal['SourcePath']
    $saved = [string]$Journal['OutputPath']
    if (-not $saved.EndsWith(").$Container", [StringComparison]::OrdinalIgnoreCase) -or
            [IO.Path]::GetFileName($saved) -ine (Get-DistinctName $source $Container)) { return }
    # The journal can select only the deterministic sibling of this run's normal target.
    if ($ReplaceOriginal) {
        if ([IO.Path]::GetDirectoryName($saved) -ine [IO.Path]::GetDirectoryName($source)) { return }
    } else {
        if (-not $script:OutputRoot -or -not $script:SourceBase) { return }
        $relative = [IO.Path]::GetRelativePath($script:SourceBase, $source)
        if ([IO.Path]::GetDirectoryName($saved) -ine [IO.Path]::GetDirectoryName([IO.Path]::Combine($script:OutputRoot, $relative))) { return }
    }
    [void]$script:DistinctNames.Add($source)
}

function Remember-CompletedOutput([hashtable] $Journal) {
    Remember-DistinctName $Journal
    if ($Journal['Mode'] -notin 'Move', 'Replace' -or $Journal['State'] -ne 'Complete' -or
            $Journal['LocalOriginalOnly'] -or -not $Journal['OutputHash']) { return }
    $output = [IO.Path]::GetFullPath([string]$Journal['OutputPath'])
    if (-not $script:CompletedOutputs.ContainsKey($output)) { $script:CompletedOutputs[$output] = [Collections.Generic.List[hashtable]]::new() }
    $script:CompletedOutputs[$output].Add($Journal)
    # Only the explicitly selected missing single-file source needs verification
    # here. Other completed history is checked lazily if its output is selected.
    # A renamed historical result must not block unrelated new work.
    if ($Journal['SourcePath'] -ine $output -and $Journal['SourcePath'] -ieq $SourcePath -and
            -not [IO.File]::Exists($SourcePath) -and [IO.File]::Exists($output) -and
            -not ([IO.File]::GetAttributes($output) -band [IO.FileAttributes]::ReparsePoint) -and
            [IO.FileInfo]::new($output).Length -eq [long]$Journal['OutputLength'] -and
            (Get-FileHashValue $output) -eq $Journal['OutputHash']) {
        [void]$script:RecoveredMissingSources.Add($SourcePath)
    }
}

function Get-InventoryAttributes([string] $Path, [switch] $Quiet) {
    try { return [IO.File]::GetAttributes($Path) }
    catch {
        if (-not $Quiet) { Write-Log ("Skipped during discovery: $Path -- " + $_.Exception.Message) 'WARN' }
        return $null
    }
}

function Get-ContainerTargetConflicts([string] $Directory) {
    $names = [Collections.Generic.Dictionary[string,string]]::new([StringComparer]::OrdinalIgnoreCase)
    $duplicates = [Collections.Generic.Dictionary[string,Collections.Generic.List[string]]]::new([StringComparer]::OrdinalIgnoreCase)
    $blocked = [Collections.Generic.Dictionary[string,hashtable]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($candidate in [IO.Directory]::EnumerateFiles($Directory)) {
        if (-not $script:Extensions.Contains([IO.Path]::GetExtension($candidate))) { continue }
        $attributes = Get-InventoryAttributes $candidate -Quiet
        if ($null -ne $attributes -and ($attributes -band [IO.FileAttributes]::ReparsePoint)) { continue }
        if ($script:ExcludedPaths.Contains([IO.Path]::GetFullPath($candidate))) { continue }
        # Reserve even an unavailable sibling's destination, including when only
        # one file is selected. Other destinations can proceed independently.
        $stem = [IO.Path]::GetFileNameWithoutExtension($candidate)
        if ($names.TryAdd($stem,$candidate)) { continue }
        if (-not $duplicates.ContainsKey($stem)) {
            $duplicates[$stem] = [Collections.Generic.List[string]]::new()
            $duplicates[$stem].Add($names[$stem])
        }
        $duplicates[$stem].Add($candidate)
    }
    # Only equal stems can map to the same filename. Avoid looking up a job
    # record for every ordinary sibling just to check one selected file.
    foreach ($group in $duplicates.Values) {
        $targets = [Collections.Generic.Dictionary[string,Collections.Generic.List[string]]]::new([StringComparer]::OrdinalIgnoreCase)
        try {
            foreach ($candidate in $group) {
                $target = Get-VideoOutputPath $candidate ([bool]$ReplaceOriginal)
                if (-not $targets.ContainsKey($target)) { $targets[$target] = [Collections.Generic.List[string]]::new() }
                $targets[$target].Add($candidate)
            }
        } catch {
            if ($script:StopRequested) { throw }
            $failure = @{ Reason = $_.Exception.Message; Collision = $false }
            foreach ($candidate in $group) { $blocked[$candidate] = $failure }
            continue
        }
        foreach ($entry in $targets.GetEnumerator()) {
            if ($entry.Value.Count -lt 2) { continue }
            # Resolve equal stems before any worker moves its input. Never
            # claim an existing container or another input's normal destination.
            $blockedPath = $entry.Key
            $distinct = $Limit -eq 0 -and -not [IO.File]::Exists($entry.Key) -and -not [IO.Directory]::Exists($entry.Key)
            $reserved = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
            foreach ($candidate in $entry.Value) {
                $leaf = Get-DistinctName $candidate $Container
                if (-not $distinct) { break }
                if (-not $leaf -or $script:DistinctNames.Contains($candidate)) { $distinct = $false; break }
                if ($names.ContainsKey([IO.Path]::GetFileNameWithoutExtension($leaf)) -or -not $reserved.Add($leaf)) {
                    $blockedPath = [IO.Path]::Combine([IO.Path]::GetDirectoryName($entry.Key), $leaf)
                    $distinct = $false
                    break
                }
            }
            if ($distinct) {
                foreach ($candidate in $entry.Value) { [void]$script:DistinctNames.Add($candidate) }
                continue
            }
            $filenames = ($entry.Value | ForEach-Object { [IO.Path]::GetFileName($_) }) -join ', '
            $reason = "Output filename collision: $filenames cannot use separate names safely. Blocked path: $blockedPath. Rename a source or choose a separate output folder, then retry."
            $failure = @{ Reason = $reason; Collision = $true }
            foreach ($candidate in $entry.Value) { $blocked[$candidate] = $failure }
        }
    }
    return $blocked
}

function Test-OwnerProcess {
    if ($OwnerProcessId -le 0) { return $true }
    $owner = $null
    try {
        $owner = [Diagnostics.Process]::GetProcessById($OwnerProcessId)
        return -not $owner.HasExited -and [ulong]$owner.StartTime.ToUniversalTime().ToFileTimeUtc() -eq $OwnerStartFileTime
    }
    catch { return $false }
    finally { if ($owner) { $owner.Dispose() } }
}

function Test-RunControlBudgetRevision {
    if (-not $script:ControlState.Contains('CpuBudgetRevision')) { return }
    $revision = 0L
    if (-not [long]::TryParse([string]$script:ControlState['CpuBudgetRevision'], [ref]$revision) -or $revision -lt 0) { return }
    if ($revision -eq $script:CpuBudgetRevision) { return }
    $script:CpuBudgetRevision = $revision
    # The shared CPU budget also covers this runner's copying and hashing.
    # Every phase needs observations from the new budget before reuse.
    $script:Rates.Clear()
    foreach ($key in @('Encode', 'Decode', 'Analysis')) { $script:CpuRateWarmup[$key] = $true }
    $script:EtaState = $null
    if ($script:ActiveProgress) { $script:ActiveProgress['Ready'] = $false; $script:ActiveProgress['BudgetInterrupted'] = $true }
    $script:ObservedBytesAtBudgetChange = $script:ObservedInputBytes
    $script:ObservedSecondsAtBudgetChange = $script:ObservedProcessingSeconds
    $script:RecentProcessingCost = 0.0
    $script:FinishedBytesAtBudgetChange = $script:FinishedInputBytes
    $script:ConcurrentBudgetStart = if ($script:ConcurrentTimer) { $script:ConcurrentTimer.Elapsed.TotalSeconds } else { 0.0 }
}

function Test-RunControl([switch] $Boundary, [switch] $Admission) {
    if (-not $script:Restoring -and $WorkerCancellation -and $WorkerCancellation.IsCancellationRequested) {
        $script:StopRequested = $true; $script:StopBatch = $true
        throw [OperationCanceledException]::new('Coordinator requested a safe stop and restoration.')
    }
    if (-not $ControlPath -and $OwnerProcessId -le 0) { return }
    $paused = $false
    do {
        if (-not $script:Restoring -and $WorkerCancellation -and $WorkerCancellation.IsCancellationRequested) { $script:ControlState['Stop'] = $true }
        if ($Boundary -or $Admission -or ([DateTime]::UtcNow - $script:ControlLastRead).TotalMilliseconds -ge 100) {
            if ($ControlPath -and [IO.File]::Exists($ControlPath)) {
                try {
                    $candidate = [IO.File]::ReadAllText($ControlPath) | ConvertFrom-Json -AsHashtable
                    if ($candidate -is [hashtable] -or $candidate -is [Collections.Specialized.OrderedDictionary]) {
                        $script:ControlState = $candidate
                        if ($candidate['CpuBackgroundProcessing'] -is [bool]) { $script:CpuBackgroundProcessing = $candidate['CpuBackgroundProcessing'] }
                    }
                }
                catch { }
            }
            $script:ControlLastRead = [DateTime]::UtcNow
        }
        # Restoration honours the current disk preference and must finish even after a stop.
        if ($script:Restoring) { return }
        if ($OwnerProcessId -gt 0 -and ($Boundary -or ([DateTime]::UtcNow - $script:OwnerLastCheck).TotalMilliseconds -ge 1000)) {
            $script:OwnerLastCheck = [DateTime]::UtcNow
            if (-not (Test-OwnerProcess)) {
                $script:ControlState['Stop'] = $true
                Write-Log 'The application owner ended or its process identity changed; stopping and restoring moved originals.' 'WARN'
            }
        }
        Test-RunControlBudgetRevision
        if ($script:ControlState['Stop']) {
            if (-not $script:StopRequested) { $script:StopRequested = $true; Write-ProgressEvent 'StopRequested' }
            $script:StopBatch = $true
            throw [OperationCanceledException]::new('Stop requested; restoring moved originals before exit.')
        }
        if (-not $Boundary -or -not $script:ControlState['Pause']) { break }
        if (-not $paused) { Write-ProgressEvent 'Paused'; Write-Log 'Paused at a completed file/phase boundary.'; $paused = $true }
        $pauseClock = [Diagnostics.Stopwatch]::StartNew()
        [Threading.Thread]::Sleep(100)
        $script:PausedSeconds += $pauseClock.Elapsed.TotalSeconds
    } while ($true)
    if ($paused) { Write-ProgressEvent 'Resumed'; Write-Log 'Resumed.' }
}

function Test-DrainBoundary {
    if ($WorkerMode -or $script:SafetyStopReason -or $script:StopRequested -or -not $script:ControlState['StopAfterCurrentVideo']) { return $false }
    $script:StoppedAfterCurrentVideo = $true; $script:StopRequested = $true
    Write-ProgressEvent 'StoppedAfterCurrentVideo'
    Write-Log 'Active videos finished verification and return. Remaining queue is being saved.'
    return $true
}

function Write-VideoResultProgress([Collections.IDictionary] $Result) {
    # Failed attempts update live counts and remain eligible for review/retry.
    # QueueComplete is reserved for verified publication or a final safe skip.
    if ($Result['Status'] -eq 'Failed' -or ($Result['QueueComplete'] -eq $true -and $Result['Status'] -in 'Kept', 'Replaced', 'Skipped')) {
        Write-ProgressEvent 'VideoResult' @{ Result = $Result }
    }
}

function Add-VideoResult([hashtable] $Journal, [string] $Status, [string] $Reason = '', [string[]] $Reasons = @()) {
    if ($script:RecoveryActive) { return }
    $containerCopy = $Journal['ContainerCopy'] -eq $true -and $Status -in 'Kept', 'Replaced'
    $repairedAudio = $Journal.ContainsKey('AudioRepairStream') -and $Status -in 'Kept', 'Replaced'
    if ($repairedAudio) {
        $Reason = "Recovered AC-3 audio stream $($Journal['AudioRepairStream']). Sound at damaged frames may be missing or altered."
        if ($Journal['AudioRepairOriginalBackup']) { $Reason += " Original backup: $($Journal['AudioRepairOriginalBackup'])" }
    }
    if ($containerCopy -and -not $Reason) { $Reason = 'Copied the retained tracks into the selected container.' }
    $reasonList = @($Reasons)
    if (-not $reasonList.Count -and $Reason) { $reasonList = @($Reason) }
    $result = [ordered]@{ SourcePath = $Journal['SourcePath']; OutputPath = $(if ($Status -in 'Skipped', 'Failed') { $null } else { $Journal['OutputPath'] })
        OriginalBytes = $Journal['SourceLength']; OutputBytes = $Journal['OutputLength']; SavingPercent = $Journal['SavingPercent']
        SourceHash = $Journal['SourceHash']; OutputHash = $Journal['OutputHash']; DurationSeconds = $Journal['MediaDuration']; Status = $Status; Reason = $Reason; Reasons = @($reasonList); ContainerCopy = $containerCopy
        QueueComplete = [bool](-not $script:CurrentJob -and $Status -in 'Kept', 'Replaced', 'Skipped') }
    if ($repairedAudio) {
        $result['AudioRepairStream'] = $Journal['AudioRepairStream']
        $result['AudioRepairOriginalBackup'] = $Journal['AudioRepairOriginalBackup']
    }
    $script:Results.Add($result)
    if (-not $WorkerMode -and ($result['QueueComplete'] -or ($Status -eq 'Failed' -and -not $script:CurrentJob))) { Write-VideoResultProgress $result }
}

function Get-FreeBytes([string] $Directory) {
    [ulong]$available = 0; [ulong]$total = 0; [ulong]$free = 0
    $directoryWithSlash = $Directory.TrimEnd('\', '/') + '\'
    if (-not [VideoLibraryDiskSpace]::GetDiskFreeSpaceEx($directoryWithSlash, [ref]$available, [ref]$total, [ref]$free)) {
        throw [ComponentModel.Win32Exception]::new([Runtime.InteropServices.Marshal]::GetLastWin32Error(), "Cannot read free space for $Directory")
    }
    return [long][Math]::Min([ulong]$available, [ulong][long]::MaxValue)
}

function Test-BatchResultScope([hashtable] $Journal) {
    return -not $script:RecoveryActive -or $SelectedRecoveryOnly -or (Test-RecoverySelection ([string]$Journal['SourcePath']))
}

function Add-ReplacementResult([hashtable] $Journal) {
    if (-not (Test-BatchResultScope $Journal)) { return }
    $script:Counts.Replaced++
    Add-VideoResult $Journal 'Replaced'
}

function Assert-FreeBytes([string] $Directory, [long] $Needed, [long] $Reserve = 0) {
    $available = Get-FreeBytes $Directory
    if ($available -lt ($Needed + $Reserve + $script:HeadroomBytes)) {
        throw ('Space check: {0} has {1:N2} GiB available; needs {2:N2} GiB including reserve and headroom.' -f
            $Directory, ($available / 1GB), (($Needed + $Reserve + $script:HeadroomBytes) / 1GB))
    }
}

function Get-TextHash([string] $Text) {
    return [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($Text))).ToLowerInvariant()
}

function Get-FileHashValue([string] $Path) {
    $stream = [IO.FileStream]::new($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
    try { return Get-StreamHashValue $stream 'Checking SHA-256' }
    finally { $stream.Dispose() }
}

function Get-StreamHashValue([IO.Stream] $Stream, [string] $Operation) {
    $hasher = [Security.Cryptography.IncrementalHash]::CreateHash([Security.Cryptography.HashAlgorithmName]::SHA256)
    $buffer = [byte[]]::new(8MB); $done = 0L; $timer = [Diagnostics.Stopwatch]::StartNew()
    try {
        $appliedBackground = $null
        while ($true) {
            if ($Stream -is [IO.FileStream] -and $appliedBackground -ne $script:CpuBackgroundProcessing) {
                [void][VideoLibraryDiskSpace]::TrySetMediaIoPriority($Stream, $script:CpuBackgroundProcessing)
                $appliedBackground = $script:CpuBackgroundProcessing
            }
            $read = $Stream.Read($buffer, 0, $buffer.Length)
            if ($read -eq 0) { break }
            Test-RunControl
            $hasher.AppendData($buffer, 0, $read); $done += $read
            Update-WorkProgress $Operation $done $Stream.Length $timer.Elapsed.TotalSeconds 'bytes' 'Hash'
        }
        Update-WorkProgress $Operation $done $Stream.Length $timer.Elapsed.TotalSeconds 'bytes' 'Hash' -Complete
        return [Convert]::ToHexString($hasher.GetHashAndReset()).ToLowerInvariant()
    }
    finally { $hasher.Dispose() }
}

function Assert-RecordedTemporary([string] $Path, [long] $ExpectedLength, [string] $ExpectedHash, [string] $Kind) {
    # An old pathname does not prove ownership after interruption. Never delete
    # or truncate a mismatching file in order to restart a copy at that name.
    $temporary = $null
    try {
        if ($ExpectedLength -le 0 -or $ExpectedHash -notmatch '^[a-fA-F0-9]{64}$') { throw 'The journal has no complete expected content record.' }
        $temporary = [VideoLibraryDiskSpace]::OpenOrdinaryTemporaryRead($Path)
        if ($temporary.Length -ne $ExpectedLength -or (Get-StreamHashValue $temporary 'Checking retained temporary media') -ine $ExpectedHash) {
            throw 'Its full content differs from the journal.'
        }
    }
    catch { throw ("Existing $Kind temporary could not be verified and has been retained unchanged for review. " + $_.Exception.Message) }
    finally { if ($temporary) { $temporary.Dispose() } }
}

function Copy-CheckedPrefix([IO.FileStream] $Expected, [IO.FileStream] $Partial, [Security.Cryptography.IncrementalHash] $Hasher) {
    if ($Partial.Length -gt $Expected.Length) { throw 'The retained partial is longer than the recorded media.' }
    if ($Partial.Length -eq 0) { return }
    [void][VideoLibraryDiskSpace]::TrySetMediaIoPriority($Expected, $script:CpuBackgroundProcessing)
    [void][VideoLibraryDiskSpace]::TrySetMediaIoPriority($Partial, $script:CpuBackgroundProcessing)
    $left = [byte[]]::new(4MB); $right = [byte[]]::new(4MB)
    $amount = $Partial.Length; $verified = 0L; $timer = [Diagnostics.Stopwatch]::StartNew()
    while ($verified -lt $amount) {
        Test-RunControl
        $count = [int][Math]::Min($left.Length, $amount - $verified)
        [VideoLibraryDiskSpace]::ReadWholeChunk($Expected, $left, $count)
        [VideoLibraryDiskSpace]::ReadWholeChunk($Partial, $right, $count)
        if (-not [VideoLibraryDiskSpace]::SameBytes($left, $right, $count)) {
            throw 'The interrupted transfer contains different bytes. It was retained for review.'
        }
        if ($Hasher) { $Hasher.AppendData($left, 0, $count) }
        $verified += $count
        Update-WorkProgress 'Checking interrupted transfer' $verified $amount $timer.Elapsed.TotalSeconds 'bytes' 'Hash'
    }
}

function Get-RecordedTransfer([hashtable] $Job, [switch] $Restore) {
    $journal = $Job.journal
    if ($Restore) {
        return @{ Path = [string]$journal['RestorePath']; From = $Job.inputFile; Journal = $journal; Directory = $Job.jobDirectory
            IdentityField = 'RestorationTemporaryIdentity'; Length = [long]$journal['SourceLength']; Hash = [string]$journal['SourceHash']; Kind = 'restoration' }
    }
    return @{ Path = $Job.remoteTemporary; From = $Job.encodedFile; Journal = $journal; Directory = $Job.jobDirectory
        IdentityField = 'PublicationTemporaryIdentity'; Length = [long]$journal['OutputLength']; Hash = [string]$journal['OutputHash']; Kind = 'publication' }
}

function Copy-RecordedTransfer([hashtable] $Transfer, [long] $Reserve) {
    $path = $Transfer.Path
    Assert-SelectionOrdinaryPath $path
    if ($Transfer.Length -le 0 -or $Transfer.Hash -notmatch '^[a-fA-F0-9]{64}$') {
        throw "The journal has no complete expected content record for this $($Transfer.Kind)."
    }
    if ([IO.File]::Exists($path) -and -not $Transfer.Journal[$Transfer.IdentityField]) {
        # Legacy or unknown files can only be used if the full saved hash
        # agrees. A partial prefix alone cannot establish their ownership.
        Assert-RecordedTemporary $path $Transfer.Length $Transfer.Hash $Transfer.Kind
        return
    }
    if ((Copy-Checked $Transfer.From $path ([IO.Path]::GetDirectoryName($path)) $Reserve $Transfer) -ne $Transfer.Hash) {
        throw "The $($Transfer.Kind) copy differs from the saved SHA-256. The local staging is protected."
    }
}

function Clear-RecordedTransfer([hashtable] $Transfer) {
    $path = $Transfer.Path
    if (-not $path -or -not [IO.File]::Exists($path)) { return }
    Assert-SelectionOrdinaryPath $path
    $identity = [string]$Transfer.Journal[$Transfer.IdentityField]
    if (-not $identity) { throw 'The remaining temporary has no ownership record.' }
    $file = [VideoLibraryDiskSpace]::OpenTransfer($path, $false)
    try {
        if ([VideoLibraryDiskSpace]::ArtifactIdentity($file) -cne $identity) { throw 'The remaining temporary has a different file identity.' }
        Assert-SelectionOrdinaryPath $Transfer.From -RequireExisting
        $expected = [VideoLibraryDiskSpace]::OpenOrdinaryTemporaryRead($Transfer.From)
        try {
            if ($expected.Length -ne $Transfer.Length) { throw 'The local staging does not match the recorded length.' }
            Copy-CheckedPrefix $expected $file $null
            [VideoLibraryDiskSpace]::DeleteArtifactOnClose($file)
        }
        finally { $expected.Dispose() }
    }
    finally { $file.Dispose() }
    Write-Log "Removed an interrupted temporary after verifying the completed return: $path"
}

function Copy-Checked([string] $From, [string] $To, [string] $DestinationDirectory, [long] $Reserve, [hashtable] $Transfer = $null) {
    $inputStream = $null; $outputStream = $null
    $hasher = [Security.Cryptography.IncrementalHash]::CreateHash([Security.Cryptography.HashAlgorithmName]::SHA256)
    try {
        $inputStream = [IO.FileStream]::new($From, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
        $done = 0L; $timer = [Diagnostics.Stopwatch]::StartNew()
        if ($Transfer) {
            if ($inputStream.Length -ne $Transfer.Length) { throw 'The transfer source has changed length.' }
            $existing = [IO.File]::Exists($To)
            if (-not $existing) { Assert-FreeBytes $DestinationDirectory $inputStream.Length $Reserve }
            $outputStream = [VideoLibraryDiskSpace]::OpenTransfer($To, -not $existing)
            $identity = [VideoLibraryDiskSpace]::ArtifactIdentity($outputStream)
            if ($existing) {
                if ($Transfer.Journal[$Transfer.IdentityField] -cne $identity) {
                    throw 'The partial has a different file identity and was retained for review.'
                }
                Copy-CheckedPrefix $inputStream $outputStream $hasher
                $done = $outputStream.Length
                if ($done -lt $inputStream.Length) {
                    Assert-FreeBytes $DestinationDirectory ($inputStream.Length - $done) $Reserve
                    Write-Log "Resuming $($Transfer.Kind) from $done verified bytes: $To"
                }
            }
            else {
                try {
                    $Transfer.Journal[$Transfer.IdentityField] = $identity
                    # Make the ownership durable before writing the first media
                    # byte so a restart can continue with the same exact file.
                    Save-Journal $Transfer.Journal $Transfer.Directory
                }
                catch {
                    try { [VideoLibraryDiskSpace]::DeleteArtifactOnClose($outputStream) } catch {}
                    throw
                }
            }
        }
        else {
            Assert-FreeBytes $DestinationDirectory $inputStream.Length $Reserve
            $outputStream = [IO.FileStream]::new($To, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None, 4MB, [IO.FileOptions]::SequentialScan)
        }
        $buffer = [byte[]]::new(8MB)
        $appliedBackground = $null
        while ($true) {
            if ($appliedBackground -ne $script:CpuBackgroundProcessing) {
                [void][VideoLibraryDiskSpace]::TrySetMediaIoPriority($inputStream, $script:CpuBackgroundProcessing)
                [void][VideoLibraryDiskSpace]::TrySetMediaIoPriority($outputStream, $script:CpuBackgroundProcessing)
                $appliedBackground = $script:CpuBackgroundProcessing
            }
            $read = $inputStream.Read($buffer, 0, $buffer.Length)
            if ($read -eq 0) { break }
            Test-RunControl
            Assert-FreeBytes $DestinationDirectory $read $Reserve
            $outputStream.Write($buffer, 0, $read)
            $hasher.AppendData($buffer, 0, $read)
            $done += $read
            Update-WorkProgress 'Copying video' $done $inputStream.Length $timer.Elapsed.TotalSeconds 'bytes' 'Copy'
        }
        $outputStream.Flush($true)
        Update-WorkProgress 'Copying video' $done $inputStream.Length $timer.Elapsed.TotalSeconds 'bytes' 'Copy' -Complete
        return [Convert]::ToHexString($hasher.GetHashAndReset()).ToLowerInvariant()
    }
    finally {
        if ($outputStream) { $outputStream.Dispose() }
        if ($inputStream) { $inputStream.Dispose() }
        $hasher.Dispose()
    }
}

function Save-Journal([hashtable] $Journal, [string] $Directory) {
    $Journal['UpdatedUtc'] = [DateTime]::UtcNow.ToString('o')
    $temporary = Join-Path $Directory 'job.json.new'
    $destination = Join-Path $Directory 'job.json'
    $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($Journal | ConvertTo-Json -Depth 16))
    $stream = [IO.FileStream]::new($temporary, [IO.FileMode]::Create, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try { $stream.Write($bytes, 0, $bytes.Length); $stream.Flush($true) }
    finally { $stream.Dispose() }
    [IO.File]::Move($temporary, $destination, $true)
}

function Remove-LocalFiles([string] $Directory, [string[]] $Names) {
    $resolved = [IO.Path]::GetFullPath($Directory)
    $jobsPrefix = $script:JobsRoot.TrimEnd('\') + '\'
    if (-not $resolved.StartsWith($jobsPrefix, [StringComparison]::OrdinalIgnoreCase)) { throw 'Refusing cleanup outside the jobs directory.' }
    if ([IO.File]::GetAttributes($resolved) -band [IO.FileAttributes]::ReparsePoint) { throw 'Refusing cleanup through a job reparse point.' }
    $journalPath = Join-Path $resolved 'job.json'
    if ([IO.File]::Exists($journalPath)) {
        $guard = [IO.File]::ReadAllText($journalPath) | ConvertFrom-Json -AsHashtable
        if ($guard['Mode'] -eq 'Move' -and $guard['LocalOriginalOnly'] -and @($Names | Where-Object { $_ -eq ('input' + [IO.Path]::GetExtension([string]$guard['SourcePath']).ToLowerInvariant()) }).Count) {
            throw "Protected local original cannot be removed before a verified return: $resolved"
        }
    }
    foreach ($name in $Names) {
        if ([IO.Path]::GetFileName($name) -ne $name) { throw 'Refusing cleanup of an unexpected filename.' }
        $path = Join-Path $resolved $name
        if ([IO.File]::Exists($path)) {
            if ([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReparsePoint) { throw 'Refusing cleanup of a staged reparse point.' }
            [IO.File]::Delete($path)
        }
    }
}

function Save-CreatedOutputDirectories([VideoLibraryOutputDirectories] $Owner) {
    $created = @($Owner.CreatedBelow($script:SelectedOutputRoot))
    if ($created.Count -eq 0) { return }
    # Pin ordinary ancestors against rename/replacement before opening the
    # ledger; pin the ledger itself throughout writing and read-back.
    $workPin = [VideoLibraryProjectedDirectory]::Create($script:WorkRoot)
    $ledgerPin = $null
    try {
        if (-not $workPin.FullyExisting) { throw 'The output folder ownership workspace is unavailable.' }
        $ledger = Join-Path $script:WorkRoot 'owned-output-directories'
        Assert-SelectionOrdinaryPath (Join-Path $ledger 'ownership-probe')
        [void][IO.Directory]::CreateDirectory($ledger)
        $ledgerPin = [VideoLibraryProjectedDirectory]::Create($ledger)
        if (-not $ledgerPin.FullyExisting) { throw 'The output folder ownership storage is unavailable.' }
        foreach ($folder in $created) {
            $record = [ordered]@{ Language = 'en-GB'; Schema = 1; OutputRoot = $script:SelectedOutputRoot; Path = $folder.Path
                VolumeSerial = $folder.VolumeSerial; FileIndexHigh = $folder.FileIndexHigh; FileIndexLow = $folder.FileIndexLow
                CreationTimeHigh = $folder.CreationTimeHigh; CreationTimeLow = $folder.CreationTimeLow }
            $bytes = [Text.UTF8Encoding]::new($false).GetBytes(($record | ConvertTo-Json -Compress))
            $sha = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes))
            $name = 'owned-' + [Guid]::NewGuid().ToString('N') + '-' + $sha + '.json'
            $path = Join-Path $ledger $name
            $writer = [IO.FileStream]::new($path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write,
                [IO.FileShare]::None, 4096, [IO.FileOptions]::WriteThrough)
            try { $writer.Write($bytes, 0, $bytes.Length); $writer.Flush($true) } finally { $writer.Dispose() }
            $readback = [IO.File]::ReadAllBytes($path)
            if ([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($readback)) -cne $sha) { throw 'Output folder ownership record could not be verified.' }
            $Owner.RememberRecord($folder.Path, $path, $sha)
        }
    } finally {
        if ($ledgerPin) { $ledgerPin.Dispose() }
        $workPin.Dispose()
    }
}

function Remove-UnjournalledProbeLogs([string] $Directory) {
    # A skipped candidate has never been staged. Remove only a directory whose
    # entire contents are the two known probe logs; retain every unknown entry.
    if (-not [IO.Directory]::Exists($Directory) -or
            ([IO.File]::GetAttributes($Directory) -band [IO.FileAttributes]::ReparsePoint)) { return }
    $probeNames = @('input-probe.stdout.log', 'input-probe.stderr.log')
    foreach ($entry in [IO.Directory]::EnumerateFileSystemEntries($Directory)) {
        $attributes = [IO.File]::GetAttributes($entry)
        if ([IO.Path]::GetFileName($entry) -notin $probeNames -or
                ($attributes -band ([IO.FileAttributes]::Directory -bor [IO.FileAttributes]::ReparsePoint))) { return }
    }
    Remove-LocalFiles $Directory $probeNames
    # Non-recursive removal cannot discard anything added since inspection.
    [IO.Directory]::Delete([IO.Path]::GetFullPath($Directory), $false)
}

function Remove-AbortedCopies([hashtable] $job) {
    # A failed/aborted copy workflow does not require a duplicate local original
    # once the unchanged source has been pinned and its recorded hash checked.
    # Publication/replacement and moved-original states always require recovery.
    $journal = $job.journal
    if ($DryRun -or $script:StopRequested -or -not $journal -or $job.Mode -eq 'Move' -or $job.PublishedExisting -or $job.PublishDone -or
            $journal['LocalOriginalOnly'] -or $journal['OriginalDeleted'] -or -not $journal['SourceHash'] -or $journal['OutputHash'] -or
            $journal['State'] -notin 'Staging', 'Staged', 'Encoding' -or
            $journal['BackupPath'] -or $journal['RestorePath']) { return }
    if ($journal['SourcePath'] -ine $job.Path -or $journal['OutputPath'] -ine $job.output -or $journal['Mode'] -ne $job.Mode -or
            (Get-JobIdentifier $job.Path $job.output $job.Mode) -ne $job.id) { return }
    if (($journal['TemporaryPath'] -and ([IO.File]::Exists($journal['TemporaryPath']) -or [IO.Directory]::Exists($journal['TemporaryPath']))) -or
            ($job.output -ine $job.Path -and ([IO.File]::Exists($job.output) -or [IO.Directory]::Exists($job.output)))) { return }
    # This is optional housekeeping, not moved-original restoration. A Stop
    # request may interrupt its hashes; retained copies can be cleaned explicitly.
    $pin = $null
    try {
        if ([IO.File]::GetAttributes($job.Path) -band [IO.FileAttributes]::ReparsePoint) { throw 'Source is now a reparse point.' }
        $pin = [IO.FileStream]::new($job.Path, [IO.FileMode]::Open, [IO.FileAccess]::Read,
            [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
        if ($pin.Length -ne [long]$journal['SourceLength'] -or
                (Get-StreamHashValue $pin 'Checking retained original before removing temporary copies') -ne $journal['SourceHash']) {
            throw 'Original no longer matches the staged source.'
        }
        Assert-Original $job.Path $journal
        $inputCopy = [IO.FileStream]::new($job.inputFile, [IO.FileMode]::Open, [IO.FileAccess]::Read,
            [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
        try {
            if ($inputCopy.Length -ne [long]$journal['SourceLength'] -or
                    (Get-StreamHashValue $inputCopy 'Checking redundant local input before cleanup') -ne $journal['SourceHash']) {
                throw 'Staged input no longer matches the recorded original.'
            }
        }
        finally { $inputCopy.Dispose() }
        Remove-LocalFiles $job.jobDirectory $job.stageNames
        $journal['State'] = 'Stopped'; $journal['OutputHash'] = $null; $journal['OutputLength'] = 0
        $journal['TemporaryCopiesRemoved'] = $true
        Save-Journal $journal $job.jobDirectory
        Write-Log "Temporary copies removed; verified original retained: $($job.Path)"
    }
    catch { Write-Log "Temporary copies retained for review: $($job.jobDirectory). $($_.Exception.Message)" 'WARN' }
    finally { if ($pin) { $pin.Dispose() } }
}

function Get-ErrorTail([string] $Path) {
    if (-not [IO.File]::Exists($Path)) { return '' }
    $stream = [IO.File]::OpenRead($Path)
    try {
        [void]$stream.Seek([Math]::Max(0L, [long]($stream.Length - 6000L)), [IO.SeekOrigin]::Begin)
        $reader = [IO.StreamReader]::new($stream)
        try { return $reader.ReadToEnd().Trim() } finally { $reader.Dispose() }
    }
    finally { $stream.Dispose() }
}

function Invoke-MediaTool([string] $Executable, [string[]] $Arguments, [string] $Directory, [string] $Name, [switch] $GuardSpace, [double] $MediaDuration = 0) {
    $stdoutPath = Join-Path $Directory ($Name + '.stdout.log')
    $stderrPath = Join-Path $Directory ($Name + '.stderr.log')
    # All paths are absolute. A short drive-root CWD also permits long jobs.
    # The suspended-assigned child job owns only this tool and its descendants;
    # cancellation never terminates the authoritative restoration runner.
    $tool = [VideoLibraryProbe]::StartTool($Executable, $Arguments, [IO.Path]::GetPathRoot($script:WorkRoot), $stdoutPath, $stderrPath)
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $lastProgress = -100L
    try {
        while ($true) {
            Test-RunControl
            if ($tool.HasExited -and $tool.PipesFinished) { break }
            if ($timer.ElapsedMilliseconds - $lastProgress -ge 100) {
                if ($tool.Stalled($timer.ElapsedMilliseconds, [bool]$script:ControlState['Pause'])) {
                    if ($tool.HasExited) {
                        throw "$Name exited but its output streams stayed open without activity for 30 seconds. The job was stopped."
                    }
                    throw "$Name stopped responding for 5 minutes. Check that the file and drive are accessible before retrying."
                }
                if ($MediaDuration -gt 0) {
                    $mediaDone = [double]$tool.Output.Microseconds / 1000000
                    Update-WorkProgress $Name $mediaDone $MediaDuration $timer.Elapsed.TotalSeconds 'seconds' $(if ($Name -eq 'encode') { 'Encode' } elseif($Name -eq 'first-pass'){'Analysis'}else { 'Decode' })
                }
                if ($GuardSpace) { Assert-FreeBytes $script:WorkRoot 0 $script:ReserveBytes }
                $lastProgress = $timer.ElapsedMilliseconds
            }
            # A launcher may exit first. Control and reserve checks stay active
            # until both bounded readers have drained every inherited pipe.
            [Threading.Thread]::Sleep(25)
        }
        $tool.Complete()
        if ($tool.ExitCode -ne 0) { throw "$Name failed (exit $($tool.ExitCode)): $(Get-ErrorTail $stderrPath)" }
        if ($MediaDuration -gt 0) { Update-WorkProgress $Name $MediaDuration $MediaDuration $timer.Elapsed.TotalSeconds 'seconds' $(if ($Name -eq 'encode') { 'Encode' } elseif($Name -eq 'first-pass'){'Analysis'}else { 'Decode' }) -Complete }
        return $stdoutPath
    }
    finally { $tool.Dispose() }
}

function Invoke-BoundedProbe([string] $Executable, [string[]] $Arguments, [string] $Directory, [string] $Name, [ValidateRange(1, 600)] [int] $TimeoutSeconds = 90) {
    $output = Join-Path $Directory ($Name + '.stdout.log')
    $diagnostic = Join-Path $Directory ($Name + '.stderr.log')
    $probe = [VideoLibraryProbe]::Start($Executable, $Arguments, [IO.Path]::GetPathRoot($script:WorkRoot), $output, $diagnostic)
    $timer = [Diagnostics.Stopwatch]::StartNew()
    try {
        while ($true) {
            Test-RunControl
            if ($probe.Output.TotalBytes -gt 32MB) { throw 'Metadata inspection exceeded its 32 MiB output limit.' }
            if ($timer.Elapsed.TotalSeconds -gt $TimeoutSeconds) { throw "Metadata inspection timed out after $TimeoutSeconds seconds." }
            if ($probe.HasExited -and $probe.PipesFinished) { break }
            [Threading.Thread]::Sleep(25)
        }
        $probe.Complete()
        if ($probe.ExitCode -ne 0) { throw "$Name failed (exit $($probe.ExitCode)): $(Get-ErrorTail $diagnostic)" }
        return $output
    }
    finally { $probe.Dispose() }
}

function Read-Probe([string] $Path, [string] $Directory, [string] $Name) {
    $output = Invoke-BoundedProbe $script:FfprobeExe @('-v', 'error', '-protocol_whitelist', 'file,pipe', '-show_format', '-show_streams', '-show_chapters', '-of', 'json', $Path) $Directory $Name
    $jsonOptions = if ($PSVersionTable.PSVersion -ge [version]'7.5') { @{ DateKind = 'String' } } else { @{} }
    return ([IO.File]::ReadAllText($output, [Text.UTF8Encoding]::new($false, $true)) | ConvertFrom-Json -AsHashtable @jsonOptions)
}

function Get-OrdinaryVideo([hashtable] $Probe) {
    return @($Probe['streams'] | Where-Object { $_['codec_type'] -eq 'video' -and -not $_['disposition']['attached_pic'] })
}

function Get-DamagedAc3Stream([Management.Automation.ErrorRecord] $Failure, [hashtable] $Probe,
        [string] $EncodedFile, [string] $Directory) {
    $message = $Failure.Exception.Message
    if (-not $message.StartsWith('decode failed (exit -1094995529): ', [StringComparison]::Ordinal) -or
            $message -cnotmatch '\[ac3 @ [^\r\n\]]+\] delta bit allocation strategy reserved') { return }
    $indices = @([regex]::Matches($message, '\[aist#0:(\d+)/ac3 @ [^\r\n\]]+\]') |
        ForEach-Object { $_.Groups[1].Value } | Select-Object -Unique)
    $tracks = @($Probe['streams'] | Where-Object { $_['codec_type'] -eq 'audio' -and $_['codec_name'] -eq 'ac3' })
    if ($indices.Count -gt 0) {
        if ($indices.Count -eq 1) {
            $matching = @($tracks | Where-Object { [string]$_['index'] -ceq $indices[0] })
            if ($matching.Count -eq 1) { return $matching[0] }
        }
        return
    }
    # Some builds print just the codec diagnostic, without the input stream number.
    # Isolate each candidate on the protected encoded copy before choosing a track.
    $confirmed = $null
    foreach ($track in $tracks) {
        $index = [int]$track['index']
        $arguments = @('-nostdin', '-hide_banner', '-nostats', '-v','error', '-xerror', '-err_detect','explode',
            '-protocol_whitelist','file,pipe', '-threads','1', '-i',$EncodedFile, '-map',"0:$index",
            '-abort_on','empty_output_stream', '-f','null','-')
        try {
            [void](Invoke-MediaTool $script:FfmpegExe $arguments $Directory 'audio-repair-decode')
        } catch {
            if ($script:StopRequested -or $_.Exception.Message -notlike 'audio-repair-decode failed (exit *') { throw }
            if ($confirmed -or $_.Exception.Message -cnotmatch '\[ac3 @ [^\r\n\]]+\] delta bit allocation strategy reserved') { return }
            $confirmed = $track
        }
    }
    return $confirmed
}

function Get-TrackTimeSpan([hashtable] $Stream) {
    $start = Get-MediaSeconds $Stream['start_time']
    if ($Stream['duration'] -and $Stream['duration'] -ne 'N/A') {
        $end = $start + (Get-MediaSeconds $Stream['duration'])
    }
    elseif ($Stream['tags'] -and [string]$Stream['tags']['DURATION'] -match '^(\d+):([0-5]\d):([0-5]\d(?:\.\d+)?)$') {
        $end = ([double]$Matches[1] * 3600) + ([double]$Matches[2] * 60) + (Get-MediaSeconds $Matches[3])
    }
    else { throw 'Could not establish the track duration.' }
    if ($end -le $start) { throw 'A verifiable track start and end are required.' }
    return @{ Start = $start; End = $end }
}

function Invoke-OutputDecode([string] $Path, [string] $Directory, [string] $Name, [double] $Duration) {
    $threads = @(Get-VideoInputThreadArguments (Get-BackgroundCodecThreads))
    $arguments = $threads + @('-nostdin', '-hide_banner', '-nostats', '-v', 'error', '-xerror', '-err_detect', 'explode',
        '-protocol_whitelist', 'file,pipe', '-i', $Path, '-map', '0:v:0', '-map', '0:a?',
        '-abort_on', 'empty_output', '-fps_mode:v:0', 'passthrough', '-progress', 'pipe:1', '-f', 'null', '-')
    return (Invoke-MediaTool $script:FfmpegExe $arguments $Directory $Name -GuardSpace -MediaDuration $Duration)
}

function Get-Ac3RepairNames([string] $EncodedName) {
    return @(('audio-repair' + [IO.Path]::GetExtension($EncodedName)), 'audio-repair.stdout.log', 'audio-repair.stderr.log',
        'audio-repair-decode.stdout.log', 'audio-repair-decode.stderr.log', 'audio-repair-original.partial')
}

function Repair-EncodedAc3([hashtable] $Job, [hashtable] $Track, [string] $Candidate, [long] $EncodedLength) {
    $index = [int]$Track['index']
    $rate = [int]$Track['sample_rate']
    if ($rate -notin 32000, 44100, 48000) { throw 'Audio recovery could not verify the AC-3 sample rate.' }
    $bitrate = if ([int]$Track['channels'] -le 2) { '192k' } else { '448k' }
    if ([string]$Track['bit_rate'] -match '^\d{5,6}$') { $bitrate = [string]$Track['bit_rate'] }
    $extension = [IO.Path]::GetExtension($Job.output).ToLowerInvariant()
    $format = switch ($extension) { '.mkv' { 'matroska' }; '.mov' { 'mov' }; default { 'mp4' } }
    Assert-FreeBytes $script:WorkRoot $EncodedLength $script:ReserveBytes
    Write-Log "Recovering damaged AC-3 audio in stream $index. Copying the encoded picture and other tracks."
    $arguments = @('-nostdin', '-hide_banner', '-nostats', '-v', 'warning', '-protocol_whitelist', 'file,pipe',
        "-err_detect:$index", 'ignore_err', '-copyts', '-i', $Job.encodedFile,
        '-map', '0', '-map_metadata', '0', '-map_chapters', '0', '-c', 'copy',
        "-c:$index", 'ac3', "-b:$index", $bitrate, "-threads:$index", '1', "-metadata:s:$index", 'DURATION=',
        '-avoid_negative_ts', 'disabled', '-f', $format, '-n', '-progress', 'pipe:1')
    if ($format -ne 'matroska') {
        $arguments += @(Get-MovMetadataArguments $Job.probe)
        if ($Job.journal['Settings']['OmitAuxiliaryDataTracks'] -eq $true) { $arguments += @('-write_tmcd', '0') }
    }
    $arguments += $Candidate
    [void](Invoke-MediaTool $script:FfmpegExe $arguments $Job.jobDirectory 'audio-repair' -GuardSpace -MediaDuration $Job.Duration)
}

function Assert-Ac3RepairTiming([hashtable] $Track, [hashtable] $Probe) {
    $index = [int]$Track['index']
    $timing = Get-TrackTimeSpan $Track
    $repaired = @($Probe['streams'] | Where-Object { $_['index'] -eq $index -and $_['codec_name'] -eq 'ac3' })
    if ($repaired.Count -ne 1) { throw 'Audio recovery could not verify the affected output track.' }
    $after = Get-TrackTimeSpan $repaired[0]
    # AC-3 frames contain 1536 samples. Allow two frame intervals for encoder
    # delay, end padding and muxer timestamp rounding at the original rate.
    $tolerance = 3072.0 / [int]$Track['sample_rate'] + 0.002
    if ([Math]::Abs($after.Start - $timing.Start) -gt $tolerance -or [Math]::Abs($after.End - $timing.End) -gt $tolerance) {
        throw 'Audio recovery changed the start or end of the affected track.'
    }
}

function Get-AudioRepairBackupPath([hashtable] $Job) {
    if ($Job.id -cnotmatch '^[0-9a-f]{64}$' -or $Job.journal['SourceHash'] -cnotmatch '^[0-9a-f]{64}$') {
        throw 'The original backup requires a verified source and job identifier.'
    }
    $folder = Join-Path (Join-Path $script:WorkRoot 'audio-repair-originals') ($Job.id + '-' + $Job.journal['SourceHash'].Substring(0, 16))
    return (Join-Path $folder $Job.inputName)
}

# Re-open a verified backup even on crash recovery. Keep this handle through final cleanup.
function Open-RepairBackup([hashtable] $Journal, [string] $JobDirectory) {
    if (-not $Journal.ContainsKey('AudioRepairStream')) { return $null }
    $expected = Get-AudioRepairBackupPath @{
        id = [IO.Path]::GetFileName($JobDirectory)
        journal = $Journal
        inputName = 'input' + [IO.Path]::GetExtension($Journal['SourcePath']).ToLowerInvariant()
    }
    if ($expected -ine $Journal['AudioRepairOriginalBackup']) { throw 'The AC-3 backup location is unverified. Original retained for review.' }
    Assert-SelectionOrdinaryPath $expected
    $pin = [IO.FileStream]::new($expected, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        if ($pin.Length -ne [long]$Journal['SourceLength'] -or (Get-StreamHashValue $pin 'Verifying retained AC-3 original') -cne $Journal['SourceHash']) {
            throw 'The AC-3 backup has changed. Original retained for review.'
        }
        return $pin
    } catch { $pin.Dispose(); throw }
}

function Save-AudioRepairOriginal([hashtable] $Job) {
    $backup = Get-AudioRepairBackupPath $Job
    $temporary = Join-Path $Job.jobDirectory 'audio-repair-original.partial'
    Assert-SelectionOrdinaryPath $backup
    if (-not [IO.File]::Exists($backup)) {
        [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($backup))
        Assert-SelectionOrdinaryPath $backup
        Remove-LocalFiles $Job.jobDirectory @('audio-repair-original.partial')
        $hash = Copy-Checked $Job.inputFile $temporary $script:WorkRoot $script:ReserveBytes
        if ($hash -cne $Job.journal['SourceHash'] -or (Get-FileHashValue $temporary) -cne $hash) {
            throw 'The original AC-3 backup failed its readback check.'
        }
        [IO.File]::Move($temporary, $backup, $false)
    } elseif ([IO.FileInfo]::new($backup).Length -ne [long]$Job.journal['SourceLength'] -or
            (Get-FileHashValue $backup) -cne $Job.journal['SourceHash']) {
        throw 'An existing original AC-3 backup differs from this source.'
    }
    return $backup
}

function Repair-EncodedColourTransfer([hashtable] $SourceVideo, [string] $EncodedFile, [string] $Directory, [long] $EncodedLength) {
    $transfer = [string]$SourceVideo['color_transfer']
    if ($SourceVideo['codec_name'] -ne 'mpeg4' -or $transfer -notin 'bt709', 'smpte170m') { return }

    $stageNames = @('colour-repair.mkv', 'colour-repair.stdout.log', 'colour-repair.stderr.log')
    $candidate = Join-Path $Directory $stageNames[0]
    $pin = [IO.FileStream]::new($EncodedFile, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        try {
            if ($pin.Length -ne $EncodedLength) { throw 'The encoded file changed before colour validation.' }
            $videos = @(Get-OrdinaryVideo (Read-Probe $EncodedFile $Directory 'output-probe'))
            if ($videos.Count -ne 1 -or $videos[0]['codec_name'] -ne 'hevc') { return }
            $encoded = $videos[0]
            $actual = [string]$encoded['color_transfer']
            # H.273 Table 3 defines the same transfer curve for tags 1 and 6.
            # Colour matrix, range and any reported primaries must still match.
            if ($actual -eq $transfer -or $actual -notin 'bt709', 'smpte170m' -or
                    $SourceVideo['color_space'] -ne $encoded['color_space'] -or
                    $SourceVideo['color_range'] -ne $encoded['color_range']) { return }

            $primary = [string]$SourceVideo['color_primaries']
            $restorePrimary = $primary -eq 'bt709' -and [string]$encoded['color_primaries'] -in '', 'unknown', 'unspecified'
            if (-not $restorePrimary -and $primary -ne [string]$encoded['color_primaries']) { return }

            Remove-LocalFiles $Directory $stageNames
            Assert-FreeBytes $script:WorkRoot $EncodedLength $script:ReserveBytes
            $transferCode = if ($transfer -eq 'bt709') { 1 } else { 6 }
            $metadata = "hevc_metadata=transfer_characteristics=$transferCode"
            $tags = @('-color_trc:v:0', $transfer)
            if ($restorePrimary) {
                # The original MP4 can carry explicit primaries in its container
                # even when its MPEG-4 Visual frames omit them.
                $metadata += ':colour_primaries=1'
                $tags += @('-color_primaries:v:0', 'bt709')
            }
            Write-Log "Restoring the source colour tags ($actual and $transfer use the same transfer curve)."
            [void](Invoke-MediaTool $script:FfmpegExe (@('-nostdin', '-v', 'error', '-xerror', '-protocol_whitelist', 'file,pipe',
                '-copyts', '-i', $EncodedFile, '-map', '0', '-map_metadata', '0', '-map_chapters', '0', '-c', 'copy') + $tags +
                @('-bsf:v:0', $metadata, '-f', 'matroska', '-n', $candidate)) $Directory 'colour-repair' -GuardSpace)
        } finally { $pin.Dispose() }

        Test-RunControl
        # The main job validates and fully decodes this candidate before publication.
        [IO.File]::Move($candidate, $EncodedFile, $true)
    } finally { Remove-LocalFiles $Directory $stageNames }
    return $true
}

function Get-EncoderName {
    $codec = [string]$script:Advanced.video_codec
    if ($Encoder -eq 'cpu') { return @{ h264='libx264'; hevc='libx265'; av1='libaom-av1' }[$codec] }
    $suffix = @{ nvidia='nvenc'; intel='qsv'; amd='amf' }[$Encoder]
    return $codec + '_' + $suffix
}
function Get-EncoderPixelFormat([hashtable] $Video) {
    $pixel = ([string]$Video['pix_fmt']).Replace('yuvj','yuv'); $codec = $script:Advanced.video_codec
    if ($Encoder -eq 'cpu' -and $codec -ne 'av1') {
        if ($codec -eq 'h264' -and $pixel.Contains('12le')) { throw [VideoLibraryValidationException]::new('H.264 cannot preserve a 12-bit source. Choose HEVC.') }
        return $pixel
    }
    if ($pixel -eq 'yuv420p') { return $(if ($Encoder -in 'intel','amd') { 'nv12' } else { 'yuv420p' }) }
    if ($pixel -eq 'yuv420p10le' -and $codec -ne 'h264') { return $(if ($Encoder -eq 'cpu') { 'yuv420p10le' } else { 'p010le' }) }
    throw [VideoLibraryValidationException]::new('This codec/backend cannot preserve source chroma and bit depth. Choose a compatible CPU codec.')
}
function Get-BackgroundCodecThreads {
    if (-not $script:CpuBackgroundProcessing) { return 0 }
    $budget = $script:ControlState['CpuBackgroundCodecThreads']
    if (($budget -isnot [int] -and $budget -isnot [long]) -or $budget -lt 1 -or $budget -gt 8) {
        # Older control files lack the GUI's allowance. The runner's .NET CPU
        # count can already reflect its Windows job limit.
        $budget = [Math]::Clamp([Environment]::ProcessorCount, 1, 8)
    }
    # Concurrent runspaces execute each file in sequential mode. Share the
    # allowance across the configured worker slots before launching the codec.
    if ($WorkerMode) { return [Math]::Max(1, [int][Math]::Floor($budget / $MaxConcurrentFiles)) }
    return $budget
}
function Get-VideoInputThreadArguments([int] $Threads) {
    if ($Threads -gt 0) {
        $count = [string][Math]::Min(2, $Threads)
        return @('-filter_threads', $count, '-threads:v', $count)
    }
}
function Get-VideoEncoderArguments([hashtable] $Video, [int] $Threads = 0) {
    $name = Get-EncoderName; $quality = if ($Encoder -eq 'cpu') { $CRF } else { $GPUQuality }
    $arguments = @('-c:v:0',$name)
    if ($name -eq 'libaom-av1') {
        $speed = switch ($Preset) { {$_ -in 'ultrafast','superfast','veryfast'} {8} {$_ -in 'faster','fast'} {6} 'medium' {4} 'slow' {2} default {1} }
        $arguments += @('-cpu-used:v:0',[string]$speed,'-row-mt:v:0','1','-threads:v:0',$(if ($Threads -gt 0) { [string]$Threads } else { '8' }))
    } elseif ($Encoder -eq 'cpu') { $arguments += @('-preset:v:0',$Preset) }
    elseif ($Encoder -eq 'nvidia') { $arguments += @('-preset:v:0',$GPUPreset,'-tune:v:0','hq','-rc:v:0','vbr','-multipass:v:0','fullres') }
    elseif ($Encoder -eq 'amd') { $arguments += @('-quality:v:0','balanced') }
    if ($Threads -gt 0 -and $name -eq 'libx265') {
        $arguments += @('-x265-params:v:0', ('pools={0}:frame-threads={1}' -f $Threads, [Math]::Min(2, $Threads)))
    } elseif ($Threads -gt 0 -and $name -eq 'libx264') {
        $arguments += @('-threads:v:0', [string]$Threads)
    }
    if ($script:Advanced.rate_control -eq 'bitrate') { $arguments += @('-b:v:0',([string]$script:Advanced.video_bitrate_kbps+'k')) }
    elseif ($Encoder -eq 'cpu') { $arguments += @('-crf:v:0',[string]$quality);if($name -eq 'libaom-av1'){$arguments+=@('-b:v:0','0')} }
    elseif ($Encoder -eq 'nvidia') { $arguments += @('-cq:v:0',[string]$quality,'-b:v:0','0') }
    elseif ($Encoder -eq 'intel') { $arguments += @('-global_quality:v:0',[string]$quality) }
    else { $arguments += @('-rc:v:0','cqp','-qp_i:v:0',[string]$quality,'-qp_p:v:0',[string]$quality) }
    $pixel=Get-EncoderPixelFormat $Video
    $arguments += @('-pix_fmt:v:0',$pixel)
    # MP4 can supply colour metadata through its container. Carry those values
    # into the encoder even when a decoder or filter omits them on its frames.
    foreach ($field in 'color_space', 'color_primaries', 'color_transfer', 'color_range') {
        $value = [string]$Video[$field]
        if (-not $value -or $value -in 'unknown', 'unspecified', 'reserved') { continue }
        $option = switch ($field) {
            'color_space' { '-colorspace:v:0' }
            'color_transfer' { '-color_trc:v:0' }
            default { "-${field}:v:0" }
        }
        $arguments += @($option, $value)
    }
    if($name -eq 'hevc_nvenc'){$arguments+=@('-profile:v:0',$(if($pixel -eq 'p010le'){'main10'}else{'main'}))}
    return $arguments
}
function Get-AudioEncoderArguments {
    if ($script:Advanced.audio_mode -eq 'copy') { return @('-c:a', 'copy') }
    $arguments = @('-c:a',$(if ($script:Advanced.audio_mode -eq 'opus') { 'libopus' } else { 'aac' }),'-b:a',([string]$script:Advanced.audio_bitrate_kbps+'k'))
    if ($script:Advanced.audio_channels -eq 'mono') { $arguments += @('-ac','1') }
    elseif ($script:Advanced.audio_channels -eq 'stereo') { $arguments += @('-ac','2') }
    if ($script:Advanced.audio_mode -eq 'opus') { $arguments += @('-ar','48000') }
    return $arguments
}
function Assert-EncoderCapability([hashtable] $Video) {
    Test-RunControl
    $threads = Get-BackgroundCodecThreads
    $arguments = Get-VideoEncoderArguments $Video $threads
    $test = @(Get-VideoInputThreadArguments $threads) + @('-nostdin','-hide_banner','-loglevel','error','-f','lavfi','-i','color=c=black:s=256x256:r=2:d=0.5')
    if ($script:Advanced.audio_mode -ne 'copy') { $test += @('-f','lavfi','-i','anullsrc=r=48000:cl=stereo') }
    $test += $arguments + (Get-AudioEncoderArguments) + @('-frames:v:0','1','-t','0.5','-f','null','-')
    $key = ConvertTo-Json -InputObject (@($script:FfmpegExe) + $test) -Compress
    $check = $script:CapabilityChecks.GetOrAdd($key, [hashtable]::Synchronized(@{ Passed = $false }))
    while (-not [Threading.Monitor]::TryEnter($check, 100)) { Test-RunControl }
    $name = 'encoder-check-' + [Guid]::NewGuid().ToString('N')
    try {
        if ($check.Passed) { return }
        [void](Invoke-MediaTool $script:FfmpegExe $test $script:RunRoot $name)
        $check.Passed = $true
    }
    catch { throw ('The selected video/audio encoder configuration failed its short encode check. No new original was moved. ' + $_.Exception.Message) }
    finally {
        [Threading.Monitor]::Exit($check)
        foreach ($suffix in @('.stdout.log','.stderr.log')) { $path=Join-Path $script:RunRoot ($name+$suffix); if ([IO.File]::Exists($path) -and -not ([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReparsePoint)) { [IO.File]::Delete($path) } }
    }
}
function Get-VideoFilters([hashtable] $Video, [Collections.IDictionary] $Settings = $script:EncodeSettings) {
    $advanced = if ($Settings.Contains('AdvancedEncoding')) { $Settings['AdvancedEncoding'] } else { $null }
    $width=[int]$Video['width'];$height=[int]$Video['height'];$filters=@()
    if ($advanced) {
        $horizontal=[int]$advanced['crop_left']+[int]$advanced['crop_right'];$vertical=[int]$advanced['crop_top']+[int]$advanced['crop_bottom']
        if ($horizontal+2 -gt $width -or $vertical+2 -gt $height) { throw [VideoLibraryValidationException]::new('Crop values leave fewer than two pixels; review this source.') }
        if ($advanced['deinterlace']) { $filters += 'bwdif=mode=send_frame:parity=auto:deint=all' }
        if ($horizontal -or $vertical) { $width-=$horizontal;$height-=$vertical;$filters += "crop=${width}:${height}:$($advanced['crop_left']):$($advanced['crop_top'])" }
        if ($advanced['denoise'] -eq 'light') { $filters += 'hqdn3d=1.5:1.5:6:6' } elseif ($advanced['denoise'] -eq 'medium') { $filters += 'hqdn3d=3:3:6:6' }
    }
    $cropped=@{}+$Video;$cropped['width']=$width;$cropped['height']=$height
    if ($advanced -and $advanced['deinterlace']) { $cropped['field_order']='progressive' }
    $scale=Get-VideoScale $cropped ([int]$Settings['MaxHeight']);if($scale){$filters+=$scale.Filter}
    $frame=Get-VideoFrameFilter $cropped ([string]$Settings['MaxFrameRate']);if($frame){$filters+=$frame}
    return $filters
}

function Get-CompressionStreams([hashtable] $Probe, [hashtable] $Settings) {
    foreach ($stream in $Probe['streams']) {
        if ($Settings['OmitAuxiliaryDataTracks'] -ne $true -or $stream['codec_type'] -ne 'data') { $stream }
    }
}

function Format-ExtraStream([hashtable] $Stream) {
    $type = if ($Stream['codec_type']) { $Stream['codec_type'] } else { 'unknown type' }
    $codec = if ($Stream['codec_name']) { $Stream['codec_name'] } else { $Stream['codec_tag_string'] }
    $description = if ($codec -and $codec -ne '[0][0][0][0]') { "$type, $codec" } else { $type }
    return "stream $($Stream['index']) ($description)"
}

function Get-MatroskaConversion([hashtable] $Probe, [string] $Extension) {
    if ($IncludeEfficientCodecs) { return '' }
    if (-not $RecoveredOriginalExtension -and ($Container -ne 'mkv' -or $Extension -ne '.mp4' -or
            ([string]$Probe['format']['format_name']).Split(',') -notcontains 'mp4')) { return '' }
    $videos = @(Get-OrdinaryVideo $Probe)
    if ($videos.Count -ne 1 -or $videos[0]['codec_name'] -notin 'hevc', 'av1') { return '' }
    try { $filters = @(Get-VideoFilters $videos[0]) }
    catch [VideoLibraryValidationException] { return '' }
    if ($filters.Count -or $script:Advanced.audio_mode -ne 'copy' -or $script:Advanced.rate_control -eq 'bitrate') { return 'Encode' }
    return 'Copy'
}

function Get-SkipReasons([hashtable] $Probe, [string] $MatroskaConversion = '') {
    $reasons = [Collections.Generic.List[string]]::new()
    $videos = @(Get-OrdinaryVideo $Probe)
    if ($videos.Count -eq 0) { return 'No ordinary video stream (audio-only files and cover art are ignored).' }
    if ($videos.Count -ne 1 -or @($Probe['streams'] | Where-Object { $_['codec_type'] -eq 'video' }).Count -ne 1) {
        $ordinaryCount=$videos.Count
        $coverCount=@($Probe['streams'] | Where-Object { $_['codec_type'] -eq 'video' -and $_['disposition']['attached_pic'] -eq 1 }).Count
        [void]$reasons.Add("Not converted: found $ordinaryCount picture track(s) and $coverCount cover-art track(s). Select Review Tracks to choose what to keep in a separate copy. The original is unchanged.")
    }
    $video = $videos[0]
    try {
        if ($MatroskaConversion -ne 'Copy') { [void](Get-EncoderPixelFormat $video) }
        [void](Get-VideoFilters $video)
    } catch [VideoLibraryValidationException] { [void]$reasons.Add($_.Exception.Message) }
    # Constrain this workflow to planar YUV/greyscale families so no silent
    # alpha/RGB/chroma/bit-depth conversion is accepted.
    if ($video['pix_fmt'] -notmatch '^(yuvj?(420|422|444)p(10le|12le)?|gray(10le|12le)?)$' -or
            ($video['tags'] -and $video['tags']['alpha_mode'] -and [string]$video['tags']['alpha_mode'] -ne '0')) {
        [void]$reasons.Add('Alpha/RGB/unsupported pixel format requires individual review.')
    }
    if ($video['closed_captions'] -eq 1) { [void]$reasons.Add('Embedded closed captions require a separate preservation workflow.') }
    if ($video['field_order'] -in 'tt', 'bb', 'tb', 'bt' -and -not $script:Advanced.deinterlace) { [void]$reasons.Add('Enable deinterlacing before processing interlaced video.') }
    $progressive=@{}+$video;if($script:Advanced.deinterlace){$progressive['field_order']='progressive'}
    $frameFilter = $null; $frameFilterKnown = $true
    try { $frameFilter = Get-VideoFrameFilter $progressive $MaxFrameRate } catch [VideoLibraryValidationException] { $frameFilterKnown = $false; [void]$reasons.Add($_.Exception.Message) }
    if (-not $MatroskaConversion -and $frameFilterKnown -and -not $IncludeEfficientCodecs -and -not $frameFilter -and
            $video['codec_name'] -in 'hevc', 'av1') { [void]$reasons.Add('Already HEVC/AV1; further lossy encoding is skipped by default.') }
    if ($video['color_transfer'] -in 'smpte2084', 'arib-std-b67' -or $video['color_primaries'] -eq 'bt2020') {
        [void]$reasons.Add('HDR/wide-gamut video requires a separate preservation workflow.')
    }
    foreach ($side in @($video['side_data_list'])) {
        if ($null -eq $side) { continue }
        if ($side['side_data_type'] -match 'DOVI|Dolby|Mastering display|Content light|HDR') { [void]$reasons.Add('HDR/Dolby Vision metadata requires individual review.') }
        if ($side['side_data_type'] -match 'A53|Closed Caption') { [void]$reasons.Add('Embedded closed captions require individual review.') }
        if ($side.ContainsKey('rotation') -and [double]$side['rotation'] -ne 0) { [void]$reasons.Add('Rotated video requires individual review.') }
    }
    if ($video['tags'] -and $video['tags']['rotate'] -and [double]$video['tags']['rotate'] -ne 0) { [void]$reasons.Add('Rotated video requires individual review.') }
    $streams = @(Get-CompressionStreams $Probe $script:EncodeSettings)
    $data = @($streams | Where-Object { $_['codec_type'] -eq 'data' } | ForEach-Object { Format-ExtraStream $_ })
    if ($data.Count) {
        [void]$reasons.Add("Auxiliary data tracks require review ($($data -join ', ')). Enable Omit Auxiliary Data Tracks under Compression > Encoding, or use Review Tracks for an individual copy.")
    }
    $unknown = @($streams | Where-Object { $_['codec_type'] -notin 'video', 'audio', 'subtitle', 'attachment', 'data' } | ForEach-Object { Format-ExtraStream $_ })
    if ($unknown.Count) {
        [void]$reasons.Add("Unrecognised tracks require individual review ($($unknown -join ', ')). Select Review Tracks to inspect them.")
    }
    return @($reasons.ToArray() | Select-Object -Unique)
}

function Get-Duration([hashtable] $Probe) {
    [double]$duration = 0
    if (-not [double]::TryParse([string]$Probe['format']['duration'], [Globalization.NumberStyles]::Float,
            [Globalization.CultureInfo]::InvariantCulture, [ref]$duration) -or $duration -le 0) {
        throw 'Cannot determine a positive duration; manual review is required.'
    }
    return $duration
}

function Get-VideoScale([hashtable] $Video, [int] $HeightLimit) {
    if ($HeightLimit -le 0 -or [int]$Video['height'] -le $HeightLimit) { return $null }
    $width = 2 * [int][Math]::Round(([double]$Video['width'] * $HeightLimit / ([double]$Video['height'] * 2)), [MidpointRounding]::AwayFromZero)
    if ($width -lt 2) { throw [VideoLibraryValidationException]::new('Selected resolution would produce an unsupported video width.') }
    return @{ Width = $width; Height = $HeightLimit; Filter = "scale=-2:${HeightLimit}:flags=lanczos" }
}

function Get-FrameRateRatio([object] $Value) {
    $parts = ([string]$Value).Split('/')
    if ($parts.Count -lt 1 -or $parts.Count -gt 2) { return $null }
    [long]$numerator = 0; [long]$denominator = 1
    if (-not [long]::TryParse($parts[0], [ref]$numerator) -or
            ($parts.Count -eq 2 -and -not [long]::TryParse($parts[1], [ref]$denominator)) -or
            $numerator -le 0 -or $denominator -le 0 -or $numerator -gt 1000000000 -or $denominator -gt 1000000000 -or
            ([double]$numerator / $denominator) -gt 1000) { return $null }
    return @{ Numerator = $numerator; Denominator = $denominator; Value = [double]$numerator / $denominator }
}

function Get-SourceFrameRate([hashtable] $Video) {
    foreach ($field in 'avg_frame_rate', 'r_frame_rate') {
        $rate = Get-FrameRateRatio $Video[$field]
        if ($rate) { return $rate }
    }
    return $null
}

function Get-VideoFrameFilter([hashtable] $Video, [string] $Cap) {
    # Older recovery journals omit this default key. No field-rate conversion
    # or source-rate guess is permitted for a deliberately selected cap.
    if (-not $Cap -or $Cap -eq 'original') { return $null }
    if ($Cap -notin '25', '30000/1001', '30', '50', '60000/1001', '60') { throw [VideoLibraryValidationException]::new('Choose a supported maximum frame rate.') }
    if ($Video['field_order'] -in 'tt', 'bb', 'tb', 'bt') { throw [VideoLibraryValidationException]::new('Interlaced video requires individual review before frame-rate conversion; field rate is not progressive frame rate.') }
    $source = Get-SourceFrameRate $Video; $target = Get-FrameRateRatio $Cap
    if (-not $source) { throw [VideoLibraryValidationException]::new('The source frame rate is unknown; conversion requires individual review.') }
    if ([decimal]$source.Numerator * $target.Denominator -le [decimal]$target.Numerator * $source.Denominator) { return $null }
    return "fps=fps=${Cap}:round=near"
}

function Get-AspectRatio([object] $Value) {
    $text = [string]$Value
    if ($text -notmatch '^(\d+):(\d+)$' -or [double]$Matches[2] -le 0) { return 0.0 }
    return [double]$Matches[1] / [double]$Matches[2]
}

function ConvertFrom-ProbeHex([string] $Dump) {
    $hex = [Text.StringBuilder]::new()
    foreach ($line in $Dump.Split([char]10, [StringSplitOptions]::RemoveEmptyEntries)) {
        if ($line.Length -lt 49 -or $line[8] -ne ':') { throw 'FFprobe returned an unreadable subtitle packet.' }
        [void]$hex.Append($line.Substring(10,39).Replace(' ',''))
    }
    return ,([Convert]::FromHexString($hex.ToString()))
}

function Read-SubtitleCues([string] $File, [int] $StreamIndex, [string] $Directory, [bool] $MovText) {
    $name = if ($MovText) { 'input-probe' } else { 'output-probe' }
    $log = Invoke-BoundedProbe $script:FfprobeExe @('-v','error','-protocol_whitelist','file,pipe','-select_streams',[string]$StreamIndex,
        '-show_packets','-show_streams','-show_data','-show_entries','stream=codec_name,extradata:packet=pts_time,duration_time,data','-of','json',$File) $Directory $name -TimeoutSeconds 600
    $utf8 = [Text.UTF8Encoding]::new($false,$true)
    $info = [IO.File]::ReadAllText($log,$utf8) | ConvertFrom-Json -AsHashtable
    $expected = if ($MovText) { 'mov_text' } else { 'subrip' }
    if ($info['streams'].Count -ne 1 -or $info['streams'][0]['codec_name'] -ne $expected) { throw "Subtitle stream $StreamIndex could not be verified." }
    if ($MovText) {
        # Standard tx3g display defaults followed by its Arial font table.
        # Only the optional bitrate box is irrelevant to subtitle rendering.
        $style = [Convert]::ToHexString((ConvertFrom-ProbeHex $info['streams'][0]['extradata']))
        if ($style -notmatch '^0000000001ff000000ff00000000000000000000000000010010ffffffff00000012667461620001000105417269616c(?:0000001462747274[0-9a-f]{24})?$') {
            throw [VideoLibraryValidationException]::new("Subtitle stream $StreamIndex has custom display settings. Choose Keep Original to retain them, or select Review Tracks to inspect this subtitle.")
        }
    }
    foreach ($packet in $info['packets']) {
        [byte[]]$bytes = ConvertFrom-ProbeHex $packet['data']
        $offset = 0
        if ($MovText) {
            # A plain tx3g sample contains a two-byte length and exactly its
            # text. Extra boxes can carry styles, positioning or karaoke.
            if ($bytes.Length -lt 2 -or $bytes.Length -ne (2 + [int]$bytes[0]*256 + [int]$bytes[1])) {
                throw [VideoLibraryValidationException]::new("Subtitle stream $StreamIndex contains styled or positioned cues. Choose Keep Original or select Review Tracks to inspect the subtitle.")
            }
            $offset = 2
        }
        if ($bytes.Length -eq $offset) { continue }
        $text = $utf8.GetString($bytes,$offset,$bytes.Length-$offset).Replace("`r`n","`n").Replace("`r","`n")
        $start = Get-MediaSeconds $packet['pts_time']
        $duration = Get-MediaSeconds $packet['duration_time']
        if ($duration -le 0) { throw 'A subtitle cue has no verifiable duration.' }
        [pscustomobject]@{ Text = $text; Start = $start; End = $start + $duration }
    }
}

function Assert-ConvertedSubtitle([string] $Source, [int] $InputIndex, [string] $Output, [int] $OutputIndex) {
    $directory = [IO.Path]::GetDirectoryName($Output)
    $before = @(Read-SubtitleCues $Source $InputIndex $directory $true)
    $after = @(Read-SubtitleCues $Output $OutputIndex $directory $false)
    if ($before.Count -ne $after.Count) { throw "Subtitle stream $InputIndex changed its number of cues. Original retained." }
    for ($i = 0; $i -lt $before.Count; $i++) {
        if (-not [string]::Equals($before[$i].Text,$after[$i].Text,[StringComparison]::Ordinal) -or
                [Math]::Abs($before[$i].Start-$after[$i].Start) -gt 0.002001 -or [Math]::Abs($before[$i].End-$after[$i].End) -gt 0.002001) {
            throw "Subtitle stream $InputIndex changed the text or timing of cue $($i+1). Choose Keep Original or select Review Tracks."
        }
    }
}

# MP4 edit lists can hide AAC preroll. Matroska includes CodecDelay in its
# reported end time, even though the decoder skips those samples. Only accept
# that precise case, with matching tracks and identical decoded audio.
function Test-CopiedAacPreroll([hashtable] $Original, [hashtable] $Encoded, [string] $InputFile, [string] $OutputFile) {
    if (-not $InputFile -or -not $OutputFile -or
            ([string]$Original.format.format_name).Split(',') -notcontains 'mov' -or
            $Original.streams.Count -ne 2 -or $Encoded.streams.Count -ne 2) { return $false }
    $audio = @($Original.streams | Where-Object codec_type -eq 'audio')
    if ($audio.Count -ne 1 -or $audio[0].codec_name -ne 'aac') { return $false }
    $a = $audio[0]
    $b = @($Encoded.streams | Where-Object codec_type -eq 'audio')[0]
    $rate = [int]$a['sample_rate']
    $samples = [long]$a['initial_padding']
    if ($rate -le 0 -or $samples -le 0 -or $samples -ne [long]$b['initial_padding'] -or
            $rate -ne [int]$b['sample_rate']) { return $false }
    $delay = $samples / [double]$rate
    $before = Get-TrackTimeSpan $a
    $after = Get-TrackTimeSpan $b
    $picture = Get-TrackTimeSpan (@(Get-OrdinaryVideo $Original)[0])
    $result = Get-TrackTimeSpan (@(Get-OrdinaryVideo $Encoded)[0])
    if ([Math]::Abs($before.Start - $after.Start) -gt 0.002 -or
            [Math]::Abs($after.End - $delay - $before.End) -gt 0.03 -or
            [Math]::Abs($after.End - (Get-Duration $Encoded)) -gt 0.002 -or
            [Math]::Abs($picture.Start - $result.Start) -gt 0.05 -or
            [Math]::Abs($picture.End - $result.End) -gt 0.1 -or
            [Math]::Abs((Get-Duration $Original) - [Math]::Max($result.End, ($after.End - $delay))) -gt 0.1) { return $false }
    $directory = [IO.Path]::GetDirectoryName($OutputFile)
    $hashes = foreach ($media in $InputFile, $OutputFile) {
        $argsForHash = @('-nostdin','-hide_banner','-v','error','-xerror','-err_detect','explode',
            '-protocol_whitelist','file,pipe','-i',$media,'-map','0:a:0','-c:a','pcm_s32le',
            '-abort_on','empty_output','-f','hash','-hash','sha256','-')
        # Reuse the bounded probe logs after both JSON documents have been read.
        $log = Invoke-MediaTool $script:FfmpegExe $argsForHash $directory 'output-probe' -GuardSpace
        $digest = [IO.File]::ReadAllText($log).Trim()
        if ($digest -notmatch '^SHA256=[0-9a-f]{64}$') { return $false }
        $digest
    }
    if ($hashes.Count -ne 2 -or $hashes[0] -cne $hashes[1]) { return $false }
    Write-Log 'Verified MP4 audio padding. The decoded audio matches exactly and the video timings agree.'
    return $true
}

function Assert-Streams([hashtable] $Original, [hashtable] $Encoded, [hashtable] $Settings = $script:EncodeSettings, [switch] $CopiedStreams, [string] $InputFile, [string] $OutputFile) {
    $before = @(Get-CompressionStreams $Original $Settings)
    $after = @($Encoded['streams'])
    $formats = ([string]$Encoded['format']['format_name']).Split(',')
    $movOutput = $formats -contains 'mov'
    $matroskaOutput = $formats -contains 'matroska'
    if ($Settings['OmitAuxiliaryDataTracks'] -eq $true -and $Encoded['chapters'] -and $movOutput) {
        # The MP4/MOV muxer writes a text index for retained chapter markers.
        # Allow exactly one generated chapter index. Other data fails validation.
        $chapterTrack = @($after | Where-Object { $_['codec_type'] -eq 'data' -and $_['codec_name'] -eq 'bin_data' -and $_['codec_tag_string'] -eq 'text' })
        if ($chapterTrack.Count -eq 1) {
            $after = @($after | Where-Object { $_['index'] -ne $chapterTrack[0]['index'] })
        }
    }
    $advanced=if(-not $CopiedStreams -and $Settings.ContainsKey('AdvancedEncoding')){$Settings['AdvancedEncoding']}else{$null}
    $codec=if($advanced){[string]$advanced['video_codec']}else{'hevc'}
    $audioMode=if($advanced){[string]$advanced['audio_mode']}else{'copy'}
    if ($before.Count -ne $after.Count) { throw 'Validation failed: stream count changed.' }
    for ($index = 0; $index -lt $before.Count; $index++) {
        $a = $before[$index]; $b = $after[$index]
        if ($a['codec_type'] -ne $b['codec_type']) { throw "Validation failed: stream $index type changed." }
        $expectedCodec = if ($CopiedStreams) { $a['codec_name'] } elseif ($a['codec_type'] -eq 'video') { $codec } elseif($a['codec_type'] -eq 'audio' -and $audioMode -ne 'copy'){$audioMode}else { $a['codec_name'] }
        $convertedSubtitle = $a['codec_type'] -eq 'subtitle' -and $a['codec_name'] -eq 'mov_text' -and
            ([string]$Encoded['format']['format_name']).Split(',') -contains 'matroska'
        if ($convertedSubtitle) { $expectedCodec = 'subrip' }
        if ($b['codec_name'] -ne $expectedCodec) { throw "Validation failed: stream $index codec changed unexpectedly." }
        if ($convertedSubtitle) { Assert-ConvertedSubtitle $InputFile $a['index'] $Encoded['format']['filename'] $b['index'] }
        if ($a['codec_type'] -eq 'video') {
            $geometry=@{}+$a
            if($advanced){$geometry['width']=[int]$a['width']-[int]$advanced['crop_left']-[int]$advanced['crop_right'];$geometry['height']=[int]$a['height']-[int]$advanced['crop_top']-[int]$advanced['crop_bottom']}
            $scale=if(-not $CopiedStreams){Get-VideoScale $geometry ([int]$Settings['MaxHeight'])}
            $expectedWidth=if($scale){$scale.Width}else{[int]$geometry['width']};$expectedHeight=if($scale){$scale.Height}else{[int]$geometry['height']}
            if([int]$b['width'] -ne $expectedWidth -or [int]$b['height'] -ne $expectedHeight){throw 'Validation failed: output dimensions differ from the selected crop/resolution.'}
            $beforeSar = Get-AspectRatio $a['sample_aspect_ratio']
            if ($beforeSar -gt 0) {
                $afterSar = Get-AspectRatio $b['sample_aspect_ratio']
                $expectedSar = $beforeSar * [double]$geometry['width'] * $expectedHeight / ([double]$geometry['height'] * $expectedWidth)
                $exactAspect = $afterSar -gt 0 -and [Math]::Abs($afterSar - $expectedSar) -le 0.000001
                # The Matroska muxer omits display dimensions if the nearest
                # whole display width is the coded width. Readers report 1:1.
                $rounded = $matroskaOutput -and $afterSar -eq 1 -and
                    [Math]::Round($expectedSar * $expectedWidth, [MidpointRounding]::AwayFromZero) -eq $expectedWidth
                if (-not ($exactAspect -or $rounded)) { throw 'Validation failed: picture aspect ratio changed unexpectedly.' }
            }
            if($advanced -and $advanced['deinterlace'] -and $b['field_order'] -in 'tt','bb','tb','bt'){throw 'Validation failed: deinterlacing did not produce progressive video.'}
        } elseif($a['codec_type'] -eq 'audio') {
            $channels=if($advanced -and $advanced['audio_channels'] -eq 'mono'){1}elseif($advanced -and $advanced['audio_channels'] -eq 'stereo'){2}else{[int]$a['channels']}
            $sampleRate=if($audioMode -eq 'opus'){48000}else{[int]$a['sample_rate']}
            if([int]$b['channels'] -ne $channels -or [int]$b['sample_rate'] -ne $sampleRate){throw 'Validation failed: audio channels or sample rate differ from the selected settings.'}
        }
        if ($a['codec_type'] -eq 'video' -and ([string]$a['pix_fmt']).Replace('yuvj', 'yuv') -ne ([string]$b['pix_fmt']).Replace('yuvj', 'yuv')) {
            throw 'Validation failed: video bit depth or chroma format changed.'
        }
        if ($a['codec_type'] -eq 'video') {
            $progressive=@{}+$a;if($advanced -and $advanced['deinterlace']){$progressive['field_order']='progressive'}
            $frameFilter = if (-not $CopiedStreams) { Get-VideoFrameFilter $progressive ([string]$Settings['MaxFrameRate']) }
            if ($frameFilter) {
                $expectedRate = Get-FrameRateRatio $Settings['MaxFrameRate']; $actualRate = Get-SourceFrameRate $b
                if (-not $actualRate -or [Math]::Abs($actualRate.Value - $expectedRate.Value) -gt ($expectedRate.Value * 0.001)) {
                    throw 'Validation failed: output frame rate differs from the selected maximum.'
                }
            }
            foreach ($colour in 'color_range', 'color_space', 'color_transfer', 'color_primaries') {
                if ($a[$colour] -and $a[$colour] -notin 'unknown', 'unspecified', 'reserved' -and $a[$colour] -ne $b[$colour]) {
                    $label = $colour -replace '^color_', 'colour '
                    $actual = if ($b[$colour]) { $b[$colour] } else { 'unreported' }
                    throw "Validation failed: $label changed from $($a[$colour]) to $actual."
                }
            }
        }
        foreach ($tag in 'language', 'title') {
            # Matroska omits the undefined-language tag; absent and "und" have the
            # same meaning. Real language identifiers must still match exactly.
            if ($tag -eq 'language' -and $a['tags'] -and $a['tags'][$tag] -eq 'und' -and
                    (-not $b['tags'] -or -not $b['tags'][$tag] -or $b['tags'][$tag] -eq 'und')) { continue }
            if ($a['tags'] -and $a['tags'][$tag] -and (-not $b['tags'] -or $a['tags'][$tag] -cne $b['tags'][$tag])) {
                throw "Validation failed: stream $index $tag metadata changed."
            }
        }
        foreach ($disposition in 'default', 'forced', 'hearing_impaired', 'visual_impaired', 'original', 'comment', 'dub', 'lyrics', 'karaoke') {
            if ([int]$a['disposition'][$disposition] -eq [int]$b['disposition'][$disposition]) { continue }
            # The MP4 muxer enables a track when its type has no default.
            # Accept this only when there is no other video or audio choice.
            $kind = $a['codec_type']
            if ($movOutput -and $disposition -eq 'default' -and $kind -in 'video', 'audio' -and
                    [int]$a['disposition']['default'] -eq 0 -and [int]$b['disposition']['default'] -eq 1 -and
                    @($before | Where-Object { $_['codec_type'] -eq $kind }).Count -eq 1) { continue }
            throw "Validation failed: stream $index $disposition disposition changed."
        }
    }
    $difference = (Get-Duration $Encoded) - (Get-Duration $Original)
    if ([Math]::Abs($difference) -gt 0.5 -and -not (
            $difference -gt 0 -and $matroskaOutput -and $audioMode -eq 'copy' -and
            (Test-CopiedAacPreroll $Original $Encoded $InputFile $OutputFile))) {
        throw ('Validation failed: the duration changed by {0:N3} seconds. Timing could not be verified. The original was kept.' -f [Math]::Abs($difference))
    }
    Assert-GlobalMetadata $Original $Encoded
}

function Get-MediaSeconds($Value) {
    $seconds = 0.0
    if (-not [double]::TryParse([string]$Value, [Globalization.NumberStyles]::Float, [Globalization.CultureInfo]::InvariantCulture, [ref]$seconds) -or
            -not [double]::IsFinite($seconds)) { throw 'A chapter or subtitle time could not be verified.' }
    return $seconds
}

function Assert-ChapterTimeline([hashtable] $Original, [hashtable] $Encoded) {
    $before = @($Original['chapters'] | Where-Object { $null -ne $_ })
    $after = @($Encoded['chapters'] | Where-Object { $null -ne $_ })
    if ($before.Count -ne $after.Count) { throw 'Validation failed: chapter count changed.' }
    for ($i = 0; $i -lt $before.Count; $i++) {
        $number = $i + 1
        foreach ($field in 'start_time','end_time') {
            $expected = Get-MediaSeconds $before[$i][$field]; $actual = Get-MediaSeconds $after[$i][$field]
            if ([Math]::Abs($expected - $actual) -gt 0.002001) {
                throw "Chapter $number changed its $field from $expected to $actual seconds. Choose MKV to preserve the original chapter timing."
            }
        }
        $tags = $before[$i]['tags'] ?? @{}; $result = $after[$i]['tags'] ?? @{}
        if ($tags.Count -ne $result.Count) { throw "Chapter $number changed its title or notes. Choose MKV to preserve all chapter metadata." }
        foreach ($tag in $tags.Keys) {
            $keys = @($result.Keys | Where-Object { $_ -ieq $tag })
            if ($keys.Count -ne 1 -or $result[$keys[0]] -cne $tags[$tag]) { throw "Chapter $number changed its '$tag' metadata. Original retained for review." }
        }
    }
}

function Get-RecordingTimeTicks($Value) {
    if ($Value -is [DateTime]) { return $Value.ToUniversalTime().Ticks }
    $ticks = $null
    foreach ($part in ([string]$Value).Split(';')) {
        $instant = [DateTimeOffset]::MinValue
        if ($part -notmatch '^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})$' -or
            -not [DateTimeOffset]::TryParse($part, [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::None, [ref]$instant)) { return $null }
        if ($null -ne $ticks -and $ticks -ne $instant.UtcTicks) { return $null }
        $ticks = $instant.UtcTicks
    }
    return $ticks
}

function Get-MovMetadataArguments([hashtable] $Probe) {
    $tags = $Probe['format']['tags'] ?? @{}
    $flags = '+faststart+use_metadata_tags'
    $timeKeys = @($tags.Keys | Where-Object { $_ -ieq 'creation_time' })
    if ($timeKeys.Count -eq 1) {
        $ticks = Get-RecordingTimeTicks $tags[$timeKeys[0]]
        if ($null -eq $ticks) { throw 'The source has conflicting or unreadable recording timestamps. Original retained for review.' }
        $otherTags = @($tags.Keys | Where-Object { $_ -notin 'creation_time','major_brand','minor_version','compatible_brands','encoder','encoding_tool' })
        # The native MP4 timestamp is measured in whole seconds. It is written
        # once when no additional tag needs the generic metadata dictionary.
        if (-not $otherTags.Count -and $ticks % [TimeSpan]::TicksPerSecond -eq 0) { $flags = '+faststart' }
        $canonical = [DateTime]::new($ticks,[DateTimeKind]::Utc).ToString("yyyy-MM-dd'T'HH:mm:ss.FFFFFFF'Z'",[Globalization.CultureInfo]::InvariantCulture)
        return @('-movflags',$flags,'-metadata',"creation_time=$canonical")
    }
    return @('-movflags',$flags)
}

function Assert-GlobalMetadata([hashtable] $Original, [hashtable] $Encoded) {
    Assert-ChapterTimeline $Original $Encoded
    $before = $Original['format']['tags']; $after = $Encoded['format']['tags']
    if (-not $before) { return }
    $matroskaOutput = ([string]$Encoded['format']['format_name']).Split(',') -contains 'matroska'
    # These fields describe the new muxer/container, rather than user metadata.
    $containerTags = @('encoder', 'encoding_tool', 'major_brand', 'minor_version', 'compatible_brands')
    foreach ($entry in $before.GetEnumerator()) {
        if ($entry.Key -in $containerTags) { continue }
        $keys = @()
        if ($after) {
            $keys = @($after.Keys | Where-Object { $_ -ieq $entry.Key })
            if (-not $keys.Count -and $matroskaOutput -and $entry.Key.Contains(' ')) {
                # FFmpeg writes spaces as underscores in Matroska tag names.
                # Accept the alternate spelling only if the source key is unique.
                $normalised = $entry.Key.Replace(' ', '_')
                $sourceKeys = @($before.Keys | Where-Object { $_.Replace(' ', '_') -ieq $normalised })
                if ($sourceKeys.Count -eq 1) {
                    $keys = @($after.Keys | Where-Object { $_ -ieq $normalised })
                }
            }
        }
        if ($entry.Key -ieq 'creation_time' -and $keys.Count -eq 1) {
            $expected = Get-RecordingTimeTicks $entry.Value
            $actual = Get-RecordingTimeTicks $after[$keys[0]]
            if ($null -ne $expected -and $expected -eq $actual) { continue }
            throw 'The original recording timestamp could not be preserved unambiguously. Original retained for review.'
        }
        if ($keys.Count -ne 1 -or [string]$after[$keys[0]] -cne [string]$entry.Value) {
            throw "Validation failed: global metadata '$($entry.Key)' cannot be preserved in the selected container; original retained."
        }
    }
}

function Get-FinalFrameCount([string] $Log) {
    $last = 0L
    foreach ($line in [IO.File]::ReadLines($Log)) { if ($line -match '^\s*frame=\s*(\d+)\s*$') { $last = [long]$Matches[1] } }
    return $last
}

function Assert-Original([string] $Path, [hashtable] $Journal, [switch] $VerifyHash) {
    $file = [IO.FileInfo]::new($Path)
    if (-not $file.Exists -or $file.Length -ne [long]$Journal['SourceLength'] -or $file.LastWriteTimeUtc.Ticks -ne [long]$Journal['SourceWriteTicks']) {
        throw 'The original changed or disappeared; it will not be published over or deleted.'
    }
    if ($VerifyHash -and (Get-FileHashValue $Path) -ne $Journal['SourceHash']) { throw 'The original hash changed; it will not be deleted.' }
    $file.Refresh()
    if ($file.Length -ne [long]$Journal['SourceLength'] -or $file.LastWriteTimeUtc.Ticks -ne [long]$Journal['SourceWriteTicks']) {
        throw 'The original changed during verification; it will not be deleted.'
    }
}

function Confirm-RecordedSourceMetadata([string] $Source, [string] $Output, [hashtable] $Journal, [string] $JobDirectory) {
    if ($Journal['ChapterVerificationVersion'] -eq 1) { return }
    if (-not [IO.File]::Exists($Source)) {
        # An older return may have deleted the source immediately before
        # restarting. Validate its remaining full-quality staging before cleanup.
        $Source = Join-Path $JobDirectory ('input' + [IO.Path]::GetExtension([string]$Journal['SourcePath']).ToLowerInvariant())
        if (-not [IO.File]::Exists($Source) -and $Journal['State'] -eq 'Complete' -and $Journal['OriginalDeleted']) { return }
    }
    # The caller holds the hash-verified output. FFprobe must see the same
    # source bytes we hash, even if another program tries to rename the file.
    $sourcePin = [IO.FileStream]::new($Source, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
    try {
        if ($sourcePin.Length -ne [long]$Journal['SourceLength'] -or (Get-StreamHashValue $sourcePin 'Checking original for chapter verification') -ne $Journal['SourceHash']) {
            throw 'The original no longer matches its recorded hash. It was retained for review.'
        }
        Assert-GlobalMetadata (Read-Probe $Source $JobDirectory 'input-probe') (Read-Probe $Output $JobDirectory 'output-probe')
        $Journal['ChapterVerificationVersion'] = 1
    } finally { $sourcePin.Dispose() }
}

function Complete-Published([string] $Source, [string] $Output, [hashtable] $Journal, [string] $JobDirectory, [string[]] $StageNames) {
    if ($Journal['SettingsHash'] -ne $script:SettingsHash) { throw 'Existing output used different settings; retained without modification.' }
    $published = [IO.FileStream]::new($Output, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
    try {
        $hash = Get-StreamHashValue $published 'Verifying returned output'
        if ($published.Length -ne [long]$Journal['OutputLength'] -or $hash -ne $Journal['OutputHash']) { throw 'Published output has changed; original retained.' }
        Assert-Original $Source $Journal
        Confirm-RecordedSourceMetadata $Source $Output $Journal $JobDirectory
        $Journal['State'] = 'Complete'; Save-Journal $Journal $JobDirectory
        Remove-LocalFiles $JobDirectory $StageNames
        Add-VideoResult $Journal 'Kept'
        Write-Log "VERIFIED COPY, ORIGINAL KEPT: $Output"
    }
    finally { $published.Dispose() }
}

function Complete-Replacement([hashtable] $Journal, [string] $JobDirectory, [string[]] $StageNames) {
    $repairPin = Open-RepairBackup $Journal $JobDirectory
    try {
    if ($Journal['OutputPath'] -ine $Journal['SourcePath']) { Complete-ContainerReplacement $Journal $JobDirectory $StageNames; return }
    $source = [string]$Journal['SourcePath']; $backup = [string]$Journal['BackupPath']
    $published = [IO.FileStream]::new($source, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
    try {
        $hash = Get-StreamHashValue $published 'Verifying same-name compressed file'
        if ($published.Length -ne [long]$Journal['OutputLength'] -or $hash -ne $Journal['OutputHash']) { throw 'Replacement differs from its validated encoding; all backups retained.' }
        if ([IO.File]::Exists($backup)) {
            Confirm-RecordedSourceMetadata $backup $source $Journal $JobDirectory
            $backupHandle = [VideoLibraryDiskSpace]::OpenForVerifiedDelete($backup); $original = $null
            try {
                $original = [IO.FileStream]::new($backupHandle, [IO.FileAccess]::Read, 4MB, $false)
                $originalHash = Get-StreamHashValue $original 'Verifying original backup before removal'
                if ($original.Length -ne [long]$Journal['SourceLength'] -or $originalHash -ne $Journal['SourceHash']) { throw 'Original backup differs from staged original; backup retained for review.' }
                $Journal['State'] = 'BackupVerified'; Save-Journal $Journal $JobDirectory
                $disposition = [VideoLibraryDiskSpace+FileDisposition]::new(); $disposition.DeleteFile = $true
                if (-not [VideoLibraryDiskSpace]::SetFileInformationByHandle($backupHandle, 4, [ref]$disposition, 1)) {
                    throw [ComponentModel.Win32Exception]::new([Runtime.InteropServices.Marshal]::GetLastWin32Error(), 'Verified original backup could not be removed; retained.')
                }
            }
            finally { if ($original) { $original.Dispose() }; $backupHandle.Dispose() }
        }
        elseif ($Journal['State'] -ne 'BackupVerified' -and -not $Journal['OriginalDeleted']) { throw 'Expected original backup is absent; local staging retained for review.' }
        else { Confirm-RecordedSourceMetadata $backup $source $Journal $JobDirectory }
        $Journal['OriginalDeleted'] = $true; $Journal['State'] = 'Complete'; Save-Journal $Journal $JobDirectory
        Remove-LocalFiles $JobDirectory $StageNames
        Remember-CompletedOutput $Journal
        Add-ReplacementResult $Journal
        Write-Log "REPLACED, ORIGINAL FILENAME RETAINED: $source"
    }
    finally { $published.Dispose() }
    } finally { if ($repairPin) { $repairPin.Dispose() } }
}

function Complete-ContainerReplacement([hashtable] $Journal, [string] $JobDirectory, [string[]] $StageNames) {
    $source = [string]$Journal['SourcePath']; $output = [string]$Journal['OutputPath']
    if (-not (Test-ReplacementOutputPath $Journal)) { throw 'Unexpected container replacement paths; all files retained.' }
    # Keep the final file pinned against writes/deletion while removing the exact
    # original handle. Cross-extension publication never overwrites a pathname.
    $published = [IO.FileStream]::new($output, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
    try {
        if ($published.Length -ne [long]$Journal['OutputLength'] -or (Get-StreamHashValue $published 'Verifying selected-container output') -ne $Journal['OutputHash']) {
            throw 'Selected-container output differs from its validated encoding; original and staging retained.'
        }
        if ([IO.File]::Exists($source)) {
            Confirm-RecordedSourceMetadata $source $output $Journal $JobDirectory
            $handle = [VideoLibraryDiskSpace]::OpenForVerifiedDelete($source); $original = $null
            try {
                $original = [IO.FileStream]::new($handle, [IO.FileAccess]::Read, 4MB, $false)
                if ($original.Length -ne [long]$Journal['SourceLength'] -or (Get-StreamHashValue $original 'Checking original before container replacement') -ne $Journal['SourceHash']) {
                    throw 'Original changed after staging; it will not be deleted.'
                }
                Assert-Original $source $Journal
                $Journal['State'] = 'ContainerDeleting'; Save-Journal $Journal $JobDirectory
                Test-RunControl
                # CONTAINER_SOURCE_DELETE: final verified/pinned and deletion intent durable.
                $disposition = [VideoLibraryDiskSpace+FileDisposition]::new(); $disposition.DeleteFile = $true
                if (-not [VideoLibraryDiskSpace]::SetFileInformationByHandle($handle, 4, [ref]$disposition, 1)) {
                    throw [ComponentModel.Win32Exception]::new([Runtime.InteropServices.Marshal]::GetLastWin32Error(), 'Verified original could not be removed; retained.')
                }
            }
            finally { if ($original) { $original.Dispose() }; $handle.Dispose() }
        }
        elseif ($Journal['State'] -notin 'ContainerDeleting', 'Complete' -and -not $Journal['OriginalDeleted']) {
            throw 'Original disappeared before recorded deletion; staging retained for review.'
        }
        else { Confirm-RecordedSourceMetadata $source $output $Journal $JobDirectory }
        $Journal['OriginalDeleted'] = $true; $Journal['State'] = 'Complete'; Save-Journal $Journal $JobDirectory
        Remove-LocalFiles $JobDirectory $StageNames
        Remember-CompletedOutput $Journal
        [void]$script:RecoveredMissingSources.Add($source)
        Add-ReplacementResult $Journal
        Write-Log "REPLACED, BASENAME RETAINED WITH SELECTED EXTENSION: $output"
    }
    finally { $published.Dispose() }
}

function Close-VideoSourceGuards([hashtable] $Job) {
    if (-not $Job) { return }
    foreach ($key in @('SourcePin', 'SourceLock')) {
        if ($Job[$key]) { try { $Job[$key].Dispose() } finally { $Job[$key] = $null } }
    }
    if ($Job['OutputDirectories']) {
        $Job['OutputDirectories'].ReleaseExistingDirectories()
        $Job['OutputDirectories'] = $null
    }
}

function Get-VideoJob([string] $Path) {
    if ($script:SelectionActive) {
        if (-not $script:SelectedPaths.Contains([IO.Path]::GetFullPath($Path))) { throw 'An unselected video cannot be admitted to this run.' }
    }
    $script:Counts.Examined++
    Write-Log "Examining: $Path"
    if (-not $script:Extensions.Contains([IO.Path]::GetExtension($Path))) {
        Write-UnfinishedInputSkip $Path
        return
    }
    if ($script:ExcludedPaths.Contains([IO.Path]::GetFullPath($Path))) {
        $script:Counts.Skipped++
        $reason = 'Avoided by the exact-path exclusion list; original retained without probing or compression.'
        Write-Log "SKIP: $reason $Path"
        Add-VideoResult @{ SourcePath = $Path; SourceLength = $(if ([IO.File]::Exists($Path)) { [IO.FileInfo]::new($Path).Length } else { 0L }); OutputLength = 0 } 'Skipped' $reason
        Write-ProgressEvent 'FileAvoided' @{ File = $Path; Reason = $reason }
        return
    }
    $mode = if ($MoveOriginals) { 'Move' } elseif ($ReplaceOriginal) { 'Replace' } else { 'Keep' }
    $relative = [IO.Path]::GetRelativePath($script:SourceBase, $Path)
    if ($relative -eq '..' -or $relative.StartsWith('..\') -or [IO.Path]::IsPathRooted($relative)) { throw 'Source lies outside the selected root.' }
    $output = Get-VideoOutputPath $Path ([bool]$ReplaceOriginal)
    if($script:Advanced.audio_mode -eq 'opus' -and [IO.Path]::GetExtension($output) -ne '.mkv'){throw 'Choose Matroska output for Opus audio compatibility.'}
    $id = Get-JobIdentifier $Path $output $mode
    $jobDirectory = Join-Path $script:JobsRoot $id
    $remoteTemporary = $output + '.codex-' + $id.Substring(0, 16) + '.partial'
    $inputName = 'input' + [IO.Path]::GetExtension($Path).ToLowerInvariant()
    $inputFile = Join-Path $jobDirectory $inputName
    $encodedName = 'encoded' + [IO.Path]::GetExtension($output).ToLowerInvariant()
    $encodedFile = Join-Path $jobDirectory $encodedName
    $stageNames = @($inputName, $encodedName, 'input-probe.stdout.log', 'input-probe.stderr.log', 'output-probe.stdout.log',
        'output-probe.stderr.log', 'encode.stdout.log', 'encode.stderr.log', 'decode.stdout.log', 'decode.stderr.log', 'input-decode.stdout.log', 'input-decode.stderr.log', 'first-pass.stdout.log', 'first-pass.stderr.log', 'colour-repair.mkv', 'colour-repair.stdout.log', 'colour-repair.stderr.log', 'video-pass-0.log', 'video-pass-0.log.mbtree', 'video-pass-0.log.temp', 'video-pass-0.log.mbtree.temp')
    $stageNames += @(Get-Ac3RepairNames $encodedName)
    $journal = $null; $sourceLock = $null; $retained = $false; $removeProbeLogs = $false
    $job = @{ Path = $Path; id = $id; jobDirectory = $jobDirectory; output = $output; remoteTemporary = $remoteTemporary
        inputName = $inputName; inputFile = $inputFile; encodedFile = $encodedFile; stageNames = $stageNames
        journal = $null; file = $null; probe = $null; SourceLock = $null; SourcePin = $null; OutputDirectories = $null; Duration = 0.0; AdditionalBytes = 0L
        PublishedExisting = $false; Skipped = $false; StageDone = $false; EncodeDone = $false; PublishDone = $false
        ReuseInput = $false; ReuseOutput = $false; ContainerCopy = $false; Promotion = $null; Mode = $mode; MoveDone = (-not $MoveOriginals); LocalPin = $null }
    try {
        Assert-SelectionOrdinaryPath $Path -RequireExisting
        if (-not $DryRun) {
            if ($mode -eq 'Keep') {
                # Separate-copy mode never needs source-directory write access.
                # Hold the exact source read-only for the entire transaction;
                # concurrent writers and destructive jobs cannot alter it.
                $job['SourcePin'] = [IO.FileStream]::new($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read,
                    [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
                Assert-SelectionOrdinaryPath $output
                $job['OutputDirectories'] = [VideoLibraryOutputDirectories]::Create([IO.Path]::GetDirectoryName($output), $script:SelectedOutputRoot)
                if ($job['OutputDirectories'].OwnsCreatedDirectories) {
                    $script:OutputDirectoryOwners.Add($job['OutputDirectories'])
                }
                try { Save-CreatedOutputDirectories $job['OutputDirectories'] } catch {
                    # Optional cleanup evidence must never block a valid encode.
                    # Unrecorded or incomplete identities are retained for review.
                    Write-Log 'Some output folders could not be recorded for automatic cleanup. Empty folders may need manual removal after returning the outputs.' 'WARN'
                }
                Assert-SelectionOrdinaryPath $output
                # Destination-side exclusion covers independent work roots and
                # mapped/UNC aliases to the same published destination.
                $leasePath = $output + '.codex-compress.lock'
                $sourceLock = Open-MediaFileLease $leasePath
            } else {
                $sourceLock = Open-MediaFileLease ($Path + '.codex-compress.lock')
            }
        }
        if ($mode -in 'Move', 'Replace' -and $script:CompletedOutputs.ContainsKey([IO.Path]::GetFullPath($Path))) {
            $file = [IO.FileInfo]::new($Path)
            $currentHash = Get-FileHashValue $Path
            $matches = @($script:CompletedOutputs[[IO.Path]::GetFullPath($Path)] | Where-Object {
                [long]$_['OutputLength'] -eq $file.Length -and $_['OutputHash'] -eq $currentHash
            })
            if ($matches.Count -eq 0) { throw 'A previously completed output has changed; it was retained for review instead of being encoded again.' }
            if (-not @($matches | Where-Object { $_['SettingsHash'] -eq $script:SettingsHash }).Count) {
                throw 'This completed output used different settings; it was retained without another lossy encode. Choose separate-copy mode and a new output folder to encode it deliberately.'
            }
            $script:Counts.Skipped++
            Add-VideoResult @{ SourcePath = $Path; SourceLength = $file.Length; SourceHash = $currentHash; OutputLength = 0 } 'Skipped' 'Already processed with these settings; verified completed output was not encoded again.'
            Write-Log "SKIP: verified output already processed with these settings: $Path"
            return
        }
        if ($script:RecoveredJobs.Contains($id)) { return }
        [void][IO.Directory]::CreateDirectory($jobDirectory)
        if ([IO.File]::GetAttributes($jobDirectory) -band [IO.FileAttributes]::ReparsePoint) { throw 'Job directory is a reparse point; refusing to use it.' }
        $legacy = Join-Path (Join-Path $script:JobsRoot (Get-TextHash $Path.ToUpperInvariant())) 'job.json'
        if ([IO.File]::Exists($legacy)) { throw 'Legacy workflow journal found. Retain it for review and use a new WorkPath for this version.' }
        $journalPath = Join-Path $jobDirectory 'job.json'
        $journal = Get-SavedJournal $Path $output $mode
        if ($journal) {
            if ($journal['WorkflowVersion'] -ne 2 -or $journal['SourcePath'] -ine $Path -or $journal['OutputPath'] -ine $output -or
                    $journal['Mode'] -ne $mode -or $journal['Language'] -ne 'en-GB') { throw 'Unexpected or legacy job journal; use a new WorkPath after review.' }
            if ($sourceLock) { $journal['MediaLeaseVersion'] = 1 }
        }
        $file = [IO.FileInfo]::new($Path)
        if (-not $file.Exists) { [void][IO.File]::GetAttributes($Path); throw 'Source disappeared.' }
        if ($file.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Source is a reparse point; skipped for safety.' }
        Assert-SourceSnapshot $Path $journal $file
        if ($script:ExpectedSourceHolds.ContainsKey([IO.Path]::GetFullPath($Path))) {
            $reason = $script:ExpectedSourceHolds[[IO.Path]::GetFullPath($Path)]
            $script:Counts.Failed++
            Add-VideoResult @{SourcePath=$Path;SourceLength=$file.Length;OutputLength=0} 'Failed' $reason
            Write-Log "HELD FOR REVIEW: $Path -- $reason" 'WARN'
            return
        }

        if ($journal -and $journal['OutputHash'] -and [IO.File]::Exists($output) -and ($mode -eq 'Keep' -or $journal['State'] -in 'Replaced', 'BackupVerified', 'ContainerPublishing', 'ContainerPublished', 'ContainerDeleting', 'MovePublished', 'Complete')) {
            if ($journal['State'] -eq 'Complete' -and $journal['SettingsHash'] -ne $script:SettingsHash) {
                throw 'Existing output used different settings; retained without modification. Choose a new output folder for a separate copy with the new settings.'
            }
            if ($mode -eq 'Keep' -and -not $DryRun) {
                $currentHash = Get-FileHashValue $Path
                if ($currentHash -eq $journal['OutputHash'] -and $currentHash -ne $journal['SourceHash']) {
                    Write-Log "SKIP: source already contains the validated compressed sample: $Path"
                    $script:Counts.Skipped++
                    Add-VideoResult $journal 'Skipped' 'Source already contains the validated compressed sample.'
                    return
                }
                if ($currentHash -ne $journal['SourceHash']) { throw 'Source changed since its test copy was made; the old copy cannot be used as a preview.' }
            }
            # Reusing an existing sample must consume the one-file sample limit.
            $script:Counts.Eligible++
            if ($DryRun) { Write-Log "PREVIEW: existing published output requires hash verification: $output"; $script:Counts.Skipped++; return }
            $job['PublishedExisting'] = $true; $job['journal'] = $journal; $job['file'] = $file
            $job['SourceLock'] = $sourceLock; $retained = $true
            return $job
        }
        if (($mode -eq 'Keep' -or $output -ine $Path) -and ([IO.File]::Exists($output) -or [IO.Directory]::Exists($output))) { throw "Output filename collision: $output already exists. EncBy could not verify it as the output for this video. Choose another output folder or rename the source, then retry." }
        if (-not $DryRun -and -not $job.SourcePin) {
            # Bind the admission probe to the source hash obtained during staging.
            $job['SourcePin'] = [IO.FileStream]::new($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
        }
        $probe = Read-Probe $Path $jobDirectory 'input-probe'
        $extension = [IO.Path]::GetExtension($Path).ToLowerInvariant()
        $formatNames = @(([string]$probe['format']['format_name']).Split(','))
        $containerSkip = if ($RecoveredOriginalExtension) {
            if ($formatNames -notcontains 'matroska') { 'The verified recovery input must be a Matroska file.' }
            elseif ($Container -eq 'original' -and $RecoveredOriginalExtension -notin '.mp4', '.mkv', '.mov', '.m4v') {
                'Keep Original cannot write this file type. Choose MP4 or Matroska to compress the recovery copy.'
            }
        } elseif ($Container -eq 'original' -and ($extension -notin '.mp4', '.mkv', '.mov', '.m4v' -or
                ($extension -eq '.mkv' -and $formatNames -notcontains 'matroska') -or
                ($extension -ne '.mkv' -and $formatNames -notcontains 'mov' -and $formatNames -notcontains 'mp4'))) {
            'The original container is unsupported for this conversion. Choose MP4 or Matroska output.'
        } else { $null }
        $skipReasons = @()
        if ($containerSkip) { $skipReasons += $containerSkip }
        $matroskaConversion = Get-MatroskaConversion $probe $extension
        $job['ContainerCopy'] = $matroskaConversion -eq 'Copy'
        $skipReasons += @(Get-SkipReasons $probe $matroskaConversion)
        if ([IO.Path]::GetExtension($output) -eq '.mkv') {
            foreach ($stream in $probe['streams']) {
                if ($stream['codec_name'] -ne 'mov_text') { continue }
                try { $null = Read-SubtitleCues $Path $stream['index'] $jobDirectory $true }
                catch [VideoLibraryValidationException] { $skipReasons += $_.Exception.Message }
            }
        } else {
            foreach ($chapter in $probe['chapters']) {
                $tags = $chapter['tags']
                if ($tags -and @($tags.Keys | Where-Object { $_ -ine 'title' }).Count) {
                    $skipReasons += 'This video has chapter notes that MP4/MOV cannot retain. Choose Matroska to keep the complete chapters.'
                    break
                }
            }
        }
        $skipReasons = @($skipReasons | Select-Object -Unique)
        $skip = $skipReasons -join " "
        if ($skip) {
            Write-Log "SKIP: $skip $Path"; $script:Counts.Skipped++
            Add-VideoResult @{ SourcePath = $Path; SourceLength = $file.Length; OutputLength = 0 } 'Skipped' $skip $skipReasons
            $removeProbeLogs = -not $journal
            return
        }
        [void](Get-Duration $probe)
        if (-not $DryRun -and -not $job.ContainerCopy) { Assert-EncoderCapability @(Get-OrdinaryVideo $probe)[0] }
        $script:Counts.Eligible++
        if ($DryRun) {
            $plannedOperation = if ($job.ContainerCopy) { 'copy retained tracks into the output container' } else { "$(Get-EncoderName), $($script:Advanced.rate_control) rate control" }
            Write-Log ('PREVIEW: {0:N2} GiB; {1}; {2}' -f ($file.Length / 1GB), $plannedOperation, $output)
        }
        $sourceDirectory = [IO.Path]::GetDirectoryName($Path)
        if (-not $job.ContainerCopy -and $journal -and $journal['State'] -eq 'Skipped' -and $journal['SettingsHash'] -eq $script:SettingsHash -and
                [long]$journal['SourceLength'] -eq $file.Length -and [long]$journal['SourceWriteTicks'] -eq $file.LastWriteTimeUtc.Ticks) {
            $reason = 'Previous result did not meet the saving threshold.'
            Write-Log "SKIP: $reason $Path"
            $script:Counts.Skipped++; Add-VideoResult $journal 'Skipped' $reason; return
        }
        $reuseInput = $journal -and $journal['SourceHash'] -and $journal['SourceLength'] -eq $file.Length -and
            $journal['SourceWriteTicks'] -eq $file.LastWriteTimeUtc.Ticks -and [IO.File]::Exists($inputFile) -and
            [IO.FileInfo]::new($inputFile).Length -eq $file.Length
        # Admission estimates space from metadata. Stage verifies the full hash under the retained pin before any reuse.
        $reuseOutput = $journal -and $journal['State'] -in 'Validated', 'Publishing', 'Published', 'Complete' -and
            $journal['SettingsHash'] -eq $script:SettingsHash -and $journal['OutputHash'] -and [IO.File]::Exists($encodedFile) -and
            [IO.FileInfo]::new($encodedFile).Length -eq [long]$journal['OutputLength'] -and (Get-FileHashValue $encodedFile) -eq $journal['OutputHash']
        $reuseOutput = $reuseOutput -and $reuseInput -and (($journal['ContainerCopy'] -eq $true) -eq $job.ContainerCopy)
        if ($mode -in 'Replace', 'Move' -and -not $reuseOutput -and $script:OutputRoot) {
            $samplePath = Get-VideoOutputPath $Path $false
            $sample = Get-SavedJournal $Path $samplePath 'Keep'
            if ($sample) {
                if ($sample['WorkflowVersion'] -eq 2 -and $sample['Mode'] -eq 'Keep' -and $sample['State'] -eq 'Complete' -and
                        $sample['SourcePath'] -ieq $Path -and $sample['OutputPath'] -ieq $samplePath -and $sample['SettingsHash'] -eq $script:SettingsHash -and
                        (($sample['ContainerCopy'] -eq $true) -eq $job.ContainerCopy) -and
                        [long]$sample['SourceLength'] -eq $file.Length -and [long]$sample['SourceWriteTicks'] -eq $file.LastWriteTimeUtc.Ticks -and
                        [IO.File]::Exists($samplePath) -and [IO.FileInfo]::new($samplePath).Length -eq [long]$sample['OutputLength'] -and
                        (Get-FileHashValue $samplePath) -eq $sample['OutputHash']) {
                    $job['Promotion'] = $sample; Write-Log "Reusing validated test copy without re-encoding: $samplePath"
                }
            }
        }
        $job['journal'] = $journal; $job['file'] = $file; $job['probe'] = $probe; $job['SourceLock'] = $sourceLock
        $job['Duration'] = Get-Duration $probe; $job['ReuseInput'] = [bool]$reuseInput; $job['ReuseOutput'] = [bool]$reuseOutput
        $job['AdditionalBytes'] = $(if ($reuseInput) { 0L } else { $file.Length }) + $(if ($reuseOutput) { 0L } else { $file.Length })
        if ([IO.Path]::GetPathRoot($output).Equals([IO.Path]::GetPathRoot($script:WorkRoot), [StringComparison]::OrdinalIgnoreCase)) {
            $job['AdditionalBytes'] += $(if ($reuseOutput) { [long]$journal['OutputLength'] } else { $file.Length })
        }
        $retained = $true
        return $job
    }
    catch {
        Write-JobFailure $job $_
        if (-not $script:StopRequested) { Add-VideoResult @{ SourcePath = $Path; SourceLength = $(if ($job.file) { $job.file.Length } else { 0 }); OutputLength = 0 } 'Failed' $_.Exception.Message }
        return $null
    }
    finally {
        if (-not $retained) {
            try {
                if ($removeProbeLogs) { Remove-UnjournalledProbeLogs $jobDirectory }
            }
            catch { Write-Log "Skipped candidate probe logs retained: $jobDirectory. $($_.Exception.Message)" 'WARN' }
            finally { if ($sourceLock) { $sourceLock.Dispose() }; $job['SourceLock'] = $null; Close-VideoSourceGuards $job }
        }
    }
}

function Get-SafetyFailureCategory([Management.Automation.ErrorRecord] $Failure) {
    if ($Failure.Exception.Message.StartsWith('Space check:')) { return 'Storage' }
    if ($Failure.Exception.Message -match '(NAS (source folder|destination|destination is|source folder is)|Source folder|Output destination).*unavailable|Cannot read free space') { return 'NetworkOrStorage' }
    $exception = $Failure.Exception
    while ($exception) {
        $code = $exception.HResult -band 0xffff
        if ($exception -is [ComponentModel.Win32Exception]) { $code = $exception.NativeErrorCode }
        if ($code -in 3, 15, 21, 39, 112, 1117, 1167, 1816) { return 'Storage' }
        if ($code -in 53, 54, 59, 64, 67, 121, 1231, 1232, 1236) { return 'Network' }
        $exception = $exception.InnerException
    }
    return ''
}

function Get-SelectedQueueOrder([string[]] $Candidates) {
    if (-not $script:SelectionActive) { return $Candidates }
    $available = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($candidate in $Candidates) { [void]$available.Add($candidate) }
    foreach ($selected in $script:SelectedOrder) { if ($available.Contains($selected)) { Write-Output $selected } }
}

function Get-QueuedVideoPaths([string] $Selected, [bool] $IsDirectory) {
    if (-not $IsDirectory) { Write-Output $Selected; return }
    $stack = [Collections.Generic.Stack[string]]::new()
    $stack.Push($Selected)
    while ($stack.Count -gt 0) {
        Test-RunControl
        $directory = $stack.Pop()
        try {
            $script:CurrentPhase = 'Inventory'
            Write-ProgressEvent 'DirectoryStarted' @{ Directory = $directory; Operation = 'Finding video files' }
            # Queue child directories independently of a rejected file or
            # basename collision in the current directory.
            foreach ($child in [IO.Directory]::EnumerateDirectories($directory)) {
                $attributes = Get-InventoryAttributes $child
                if ($null -ne $attributes -and -not ($attributes -band [IO.FileAttributes]::ReparsePoint)) { $stack.Push($child) }
            }
            foreach ($path in [IO.Directory]::EnumerateFiles($directory)) {
                if (-not $script:Extensions.Contains([IO.Path]::GetExtension($path))) { continue }
                $attributes = Get-InventoryAttributes $path
                if ($null -eq $attributes -or ($attributes -band [IO.FileAttributes]::ReparsePoint)) { continue }
                if ($script:SelectionActive -and -not $script:SelectedPaths.Contains([IO.Path]::GetFullPath($path))) { continue }
                Write-Output $path
            }
        }
        catch {
            if ($script:StopRequested) { throw }
            $script:Counts.Failed++
            Assert-FreeBytes $script:WorkRoot 0 $script:ReserveBytes
            Write-Log ("Source directory could not be queued; continuing with other directories: " + $directory + " -- " + $_.Exception.Message) 'ERROR'
        }
    }
    $script:CurrentPhase = ''
}

function Get-PreflightedSelection([string[]] $Paths) {
    if ($Container -eq 'original' -or $WorkerMode) { $Paths; return }
    $folders = @{}
    $findingSample = $Limit -eq 1 -and -not $ReplaceOriginal -and -not $DryRun
    $firstSampleConflict = $null
    $hasCandidate = $false
    foreach ($path in $Paths) {
        Test-RunControl
        $folder = [IO.Path]::GetDirectoryName($path)
        if (-not $folders.ContainsKey($folder)) {
            $state = @{ Conflicts = @{}; Error = '' }
            if ([IO.Directory]::Exists($folder)) {
                try { $state.Conflicts = Get-ContainerTargetConflicts $folder }
                catch {
                    if ($script:StopRequested) { throw }
                    $state.Error = $_.Exception.Message
                }
            }
            $folders[$folder] = $state
        }
        $state = $folders[$folder]
        $conflict = $state.Conflicts[$path]
        if ($findingSample -and $conflict -and $conflict.Collision) {
            # A folder sample needs one usable file. Other destinations and
            # their source files remain untouched for the actual batch.
            if (-not $firstSampleConflict) { $firstSampleConflict = @{ Path = $path; Reason = $conflict.Reason } }
            Write-Log ("Sample candidate omitted: $path -- " + $conflict.Reason) 'WARN'
            continue
        }
        $reason = if ($state.Error) { $state.Error } elseif ($conflict) { $conflict.Reason } else { '' }
        if ($reason) {
            $script:Counts.Examined++; $script:Counts.Failed++
            Add-VideoResult @{ SourcePath = $path; SourceLength = 0; OutputLength = 0 } 'Failed' $reason
            Write-Log "Held for review: $path -- $reason" 'WARN'
        } else {
            if ($script:DistinctNames.Contains($path)) {
                Write-Log ("Shared filename. Using a separate output name: " + (Get-DistinctName $path $Container))
            }
            $hasCandidate = $true; Write-Output $path
        }
    }
    if ($firstSampleConflict -and -not $hasCandidate) {
        $reason = 'No full sample could be created from the selected videos. ' + $firstSampleConflict.Reason
        $script:Counts.Examined++; $script:Counts.Failed++
        Add-VideoResult @{ SourcePath = $firstSampleConflict.Path; SourceLength = 0; OutputLength = 0 } 'Failed' $reason
        $script:RunError = $reason
    }
}

function Write-UnfinishedInputSkip([string] $Path) {
    $reason = 'Only finished video files are compressed. An incomplete download or unsupported filename was left untouched.'
    $script:Counts.Skipped++
    Add-VideoResult @{ SourcePath=$Path; SourceLength=0; OutputLength=0 } 'Skipped' $reason
    Write-Log "SKIP: $Path -- $reason"
}

function Save-DeferredMoveReturn([hashtable] $job, [string] $Reason) {
    # A durable journal and a verified original permit other independent files
    # to proceed. Local corruption or failure to save still stops processing.
    Open-LocalOriginalPin $job
    $job.journal['ReturnPending'] = $true
    $job.journal['LastError'] = $Reason
    Save-Journal $job.journal $job.jobDirectory
    [void]$script:DeferredReturnSources.Add($job.Path)
    Write-Log "RETURN PENDING: $($job.Path) -- $Reason. Local files retained; remaining videos will continue while job storage has space." 'WARN'
}

function Write-JobFailure([hashtable] $job, [Management.Automation.ErrorRecord] $Failure) {
    if (-not $script:StopRequested) { $script:Counts.Failed++ }
    Write-Log "FAILED: $($job.Path) -- $($Failure.Exception.Message)" 'ERROR'
    if ($Failure.ScriptStackTrace) { Write-Log ("Failure stack: " + $Failure.ScriptStackTrace.Replace("`r",' ').Replace("`n",' | ')) 'ERROR' }
    if ($Failure.InvocationInfo.PositionMessage) { Write-Log ("Failure position: " + $Failure.InvocationInfo.PositionMessage.Replace("`r",' ').Replace("`n",' | ')) 'ERROR' }
    if ($job.journal -and -not $DryRun) {
        $job.journal['LastError'] = $Failure.Exception.Message
        try { Save-Journal $job.journal $job.jobDirectory }
        catch { throw ("Cannot save recovery progress; processing is stopped safely. " + $_.Exception.Message) }
    }
    # File-specific errors are retained for review. Shared job storage must
    # remain available with its configured reserve before another admission.
    Assert-FreeBytes $script:WorkRoot 0 $script:ReserveBytes
    if (-not $script:StopRequested) { Write-Log 'This video needs review. Continuing with the remaining queue.' 'WARN' }
}

function Stage-VideoJob([hashtable] $job) {
    $Path = $job.Path; $file = $job.file; $journal = $job.journal; $probe = $job.probe
    $jobDirectory = $job.jobDirectory; $stageNames = $job.stageNames; $inputFile = $job.inputFile
    $encodedFile = $job.encodedFile; $output = $job.output; $remoteTemporary = $job.remoteTemporary
    $inputName = $job.inputName; $sourceDirectory = [IO.Path]::GetDirectoryName($Path)
    if ($job.PublishedExisting) { $job['StageDone'] = $true; return }
    $reuseInput = $job.ReuseInput
    try {
        if (-not $reuseInput) {
            if ([IO.File]::Exists($remoteTemporary)) { throw 'A previous source-side temporary file exists but the source/staging journal no longer matches; review it before retrying.' }
            Remove-LocalFiles $jobDirectory $stageNames
            $journal = @{
                Language = 'en-GB'; Version = $script:EncoderVersion; WorkflowVersion = 2; SourcePath = $Path; OutputPath = $output; Mode = $job.Mode; State = 'Staging'
                TemporaryPath = $remoteTemporary; BackupPath = $null
                SourceLength = $file.Length; SourceWriteTicks = $file.LastWriteTimeUtc.Ticks; SettingsHash = $script:SettingsHash
                Settings = $script:EncodeSettings
                SourceHash = $null; OutputHash = $null; OutputLength = 0; OriginalDeleted = $false
                LocalOriginalOnly = $false; MoveStatus = 'NotMoved'; RestorePath = $null; MediaLeaseVersion = 1
            }
            Save-Journal $journal $jobDirectory
            Assert-FreeBytes $script:WorkRoot $file.Length $script:ReserveBytes
            Write-Log 'Staging batch input on local storage...'
            $journal['SourceHash'] = Copy-Checked $Path $inputFile $script:WorkRoot $script:ReserveBytes
            # Bind the readback to the exact file used by the encoder, including across pauses.
            $job['journal'] = $journal
            Open-LocalOriginalPin $job
            Assert-Original $Path $journal
            $journal['State'] = 'Staged'; Save-Journal $journal $jobDirectory
        }
        elseif ((Get-StreamHashValue $job.SourcePin 'Verifying the original against its staged copy') -ne $journal['SourceHash']) {
            throw 'The original differs from the previous staged copy. It was retained for review.'
        }
        if ($reuseInput) {
            try { Open-LocalOriginalPin $job }
            catch {
                # Only rebuild an unpublished staging copy. The source is still pinned
                # and was just hashed against this journal. Preserve the suspect bytes.
                if ($_.Exception.Message -notlike 'Local original failed verification.*' -or
                    $journal['State'] -ne 'Staged' -or $journal['MoveStatus'] -ne 'NotMoved' -or
                    $journal['OriginalDeleted'] -or $journal['LocalOriginalOnly'] -or $journal['ReturnPending'] -or
                    $journal['RestoreRequested'] -or $journal['BackupPath'] -or $journal['OutputHash'] -or
                    $job.ReuseOutput -or [IO.File]::Exists($remoteTemporary) -or
                    ([IO.File]::GetAttributes($inputFile) -band [IO.FileAttributes]::ReparsePoint)) { throw }
                $job.LocalPin.Dispose(); $job['LocalPin'] = $null
                Assert-FreeBytes $script:WorkRoot $file.Length $script:ReserveBytes
                $review = Join-Path $script:WorkRoot ('stage-review-' + [guid]::NewGuid().ToString('N'))
                [void][IO.Directory]::CreateDirectory($review)
                [IO.File]::Copy((Join-Path $jobDirectory 'job.json'), (Join-Path $review 'journal.json'))
                $fresh = Join-Path $review 'verified.tmp'
                if ((Copy-Checked $Path $fresh $script:WorkRoot $script:ReserveBytes) -ne $journal['SourceHash']) {
                    throw 'The fresh working copy does not match the recorded source. Review job storage.'
                }
                [IO.File]::Replace($fresh, $inputFile, (Join-Path $review 'suspect.bin'))
                Open-LocalOriginalPin $job
                Write-Log "Rebuilt damaged staging from the verified original. Suspect copy retained in $review" 'WARN'
            }
        }
        $journal['MediaDuration'] = $job.Duration
        if ($job.Promotion) {
            if ($journal['SourceHash'] -ne $job.Promotion['SourceHash']) { throw 'Original no longer matches the tested sample; promotion refused.' }
            # The input can outlive a change of profile. A promoted output belongs to the current profile.
            $journal['SettingsHash'] = $script:SettingsHash; $journal['Settings'] = $script:EncodeSettings
            $journal['State'] = 'Staged'; $journal['OutputHash'] = $null; $journal['OutputLength'] = 0
            foreach ($key in 'ChapterVerificationVersion','AudioRepairStream','AudioRepairOriginalBackup','SavingPercent','ContainerCopy') { $journal.Remove($key) }
            Save-Journal $journal $jobDirectory
            if ([IO.File]::Exists($encodedFile)) { Remove-LocalFiles $jobDirectory @([IO.Path]::GetFileName($encodedFile)) }
            $promotedHash = Copy-Checked $job.Promotion['OutputPath'] $encodedFile $script:WorkRoot $script:ReserveBytes
            $promotedPin = [IO.FileStream]::new($encodedFile, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
            try {
                if ($promotedPin.Length -ne [long]$job.Promotion['OutputLength'] -or $promotedHash -ne $job.Promotion['OutputHash'] -or (Get-StreamHashValue $promotedPin 'Verifying staged test sample') -ne $promotedHash) { throw 'Test sample changed during promotion; original retained.' }
                $journal['ContainerCopy'] = $job.Promotion['ContainerCopy'] -eq $true
                Assert-Streams $probe (Read-Probe $encodedFile $jobDirectory 'output-probe') $journal['Settings'] -CopiedStreams:$journal['ContainerCopy'] -InputFile $inputFile -OutputFile $encodedFile
            } finally { $promotedPin.Dispose() }
            $journal['OutputHash'] = $promotedHash; $journal['OutputLength'] = [long]$job.Promotion['OutputLength']; $journal['SavingPercent'] = $job.Promotion['SavingPercent']
            $journal['ChapterVerificationVersion'] = 1
            if ($job.Promotion.ContainsKey('AudioRepairStream')) {
                $journal['AudioRepairStream'] = $job.Promotion['AudioRepairStream']
                $journal['AudioRepairOriginalBackup'] = Save-AudioRepairOriginal $job
                Write-Log "Reused repaired audio. Original retained at $($journal['AudioRepairOriginalBackup'])" 'WARN'
            }
            $journal['State'] = 'Validated'; Save-Journal $journal $jobDirectory; $job['ReuseOutput'] = $true
        }
        if ($job.ReuseOutput -and -not $job.Promotion) {
            Assert-Streams $probe (Read-Probe $encodedFile $jobDirectory 'output-probe') $journal['Settings'] -CopiedStreams:($journal['ContainerCopy'] -eq $true) -InputFile $inputFile -OutputFile $encodedFile
            if ($job.Mode -ne 'Keep' -and $journal.ContainsKey('AudioRepairStream') -and
                    (Save-AudioRepairOriginal $job) -cne $journal['AudioRepairOriginalBackup']) {
                throw 'The recovered AC-3 output has no matching original backup.'
            }
        }
        $job['StageDone'] = $true
    }
    finally {
        $job['journal'] = $journal
        if ($job.Mode -ne 'Keep' -and $job.SourcePin) { $job.SourcePin.Dispose(); $job['SourcePin'] = $null }
    }
}

function Encode-VideoJob([hashtable] $job) {
    $Path = $job.Path; $file = $job.file; $journal = $job.journal; $probe = $job.probe
    $jobDirectory = $job.jobDirectory; $stageNames = $job.stageNames; $inputFile = $job.inputFile
    $encodedFile = $job.encodedFile; $output = $job.output; $remoteTemporary = $job.remoteTemporary
    $inputName = $job.inputName; $sourceDirectory = [IO.Path]::GetDirectoryName($Path)
    if ($job.PublishedExisting) { $job['EncodeDone'] = $true; return }
    $reuseOutput = $job.ReuseOutput
        if (-not $reuseOutput) {
            if ([IO.File]::Exists($remoteTemporary)) { throw 'A previous source-side temporary file exists; rerun with its original settings before changing settings.' }
            Remove-LocalFiles $jobDirectory @([IO.Path]::GetFileName($encodedFile))
            Assert-FreeBytes $script:WorkRoot $file.Length $script:ReserveBytes
            $journal['SettingsHash'] = $script:SettingsHash; $journal['Settings'] = $script:EncodeSettings
            $journal['ContainerCopy'] = [bool]$job.ContainerCopy
            $journal['State'] = 'Encoding'; $journal['OutputHash'] = $null
            $journal.Remove('ChapterVerificationVersion')
            $journal.Remove('AudioRepairStream')
            $journal.Remove('AudioRepairOriginalBackup')
            Save-Journal $journal $jobDirectory
            $video = @(Get-OrdinaryVideo $probe)[0]
            $streams = @(Get-CompressionStreams $probe $journal['Settings'])
            $mapping = @('-map', '0')
            if ($journal['Settings']['OmitAuxiliaryDataTracks'] -eq $true) {
                $mapping += @('-map', '-0:d?')
                $omitted = @($probe['streams'] | Where-Object { $_['codec_type'] -eq 'data' } | ForEach-Object { Format-ExtraStream $_ })
                if ($omitted.Count) { Write-Log "Omitting source data tracks from the compressed output: $($omitted -join ', ')." }
            }
            Test-RunControl
            $threads = Get-BackgroundCodecThreads
            $inputThreads = @(Get-VideoInputThreadArguments $threads)
            $encodeArguments = $inputThreads + @('-nostdin', '-hide_banner', '-nostats', '-loglevel', 'warning', '-xerror', '-noautorotate', '-i', $inputFile) + $mapping +
                @('-map_metadata', '0', '-map_chapters', '0', '-max_muxing_queue_size', '4096', '-progress', 'pipe:1')
            $frameFilter = $null
            if ($job.ContainerCopy) {
                Write-Log 'Copying retained media tracks into the output container.'
                $encodeArguments += @('-c', 'copy')
            } else {
                Write-Log "Encoding locally: $(Get-EncoderName), $($script:Advanced.rate_control) control."
                $encoderArguments = Get-VideoEncoderArguments $video $threads
                $encodeArguments += @('-c:s', 'copy', '-c:t', 'copy') + $encoderArguments + (Get-AudioEncoderArguments) +
                    @('-fps_mode:v:0', 'passthrough', '-fs', [string]$file.Length)
                $progressive=@{}+$video;if($script:Advanced.deinterlace){$progressive['field_order']='progressive'}
                $frameFilter=Get-VideoFrameFilter $progressive ([string]$journal['Settings']['MaxFrameRate'])
                $filters=@(Get-VideoFilters $video $journal['Settings'])
                if($filters.Count){$encodeArguments+=@('-filter:v:0',($filters -join ','))}
                if($script:Advanced.multipass){
                    $passRoot='\\?\'+(Join-Path $jobDirectory 'video-pass')
                    $first=$inputThreads+@('-nostdin','-hide_banner','-nostats','-v','error','-xerror','-noautorotate','-i',$inputFile,'-map','0:v:0')+$encoderArguments
                    if($filters.Count){$first+=@('-filter:v:0',($filters -join ','))}
                    $first+=@('-pass:v:0','1','-passlogfile:v:0',$passRoot,'-an','-sn','-dn','-progress','pipe:1','-f','null','-')
                    [void](Invoke-MediaTool $script:FfmpegExe $first $jobDirectory 'first-pass' -GuardSpace -MediaDuration $job.Duration)
                    $encodeArguments+=@('-pass:v:0','2','-passlogfile:v:0',$passRoot)
                }
            }
            $extension=[IO.Path]::GetExtension($output).ToLowerInvariant()
            if($extension -eq '.mkv'){$encodeArguments+=@('-f','matroska')}
            else{
                $encodeArguments+=@('-f',$(if($extension -eq '.mov'){'mov'}else{'mp4'})) + @(Get-MovMetadataArguments $probe)
                if ($journal['Settings']['OmitAuxiliaryDataTracks'] -eq $true) { $encodeArguments += @('-write_tmcd', '0') }
                $outputCodec = if ($job.ContainerCopy) { $video['codec_name'] } else { $script:Advanced.video_codec }
                if($outputCodec -eq 'hevc'){$encodeArguments+=@('-tag:v:0','hvc1')}
            }
            for ($streamIndex = 0; $streamIndex -lt $streams.Count; $streamIndex++) {
                if ($extension -eq '.mkv' -and $streams[$streamIndex]['codec_name'] -eq 'mov_text') {
                    $encodeArguments += @("-c:$streamIndex",'subrip')
                }
                $flags = @($streams[$streamIndex]['disposition'].GetEnumerator() | Where-Object { $_.Value -eq 1 } | ForEach-Object { $_.Key })
                $encodeArguments += @("-disposition:$streamIndex", $(if ($flags.Count) { $flags -join '+' } else { '0' }))
            }
            $encodeArguments += @('-n', $encodedFile)
            $encodeProgress = Invoke-MediaTool $script:FfmpegExe $encodeArguments $jobDirectory 'encode' -GuardSpace -MediaDuration $job.Duration
            if ($job.ContainerCopy) { $script:Counts.Remuxed++ } else { $script:Counts.Encoded++ }
            $encodedLength = [IO.FileInfo]::new($encodedFile).Length
            $saving = 100 * (1 - ($encodedLength / [double]$file.Length))
            if (-not $job.ContainerCopy -and $extension -eq '.mkv' -and $script:Advanced.video_codec -eq 'hevc' -and
                    $video['codec_name'] -eq 'mpeg4' -and $encodedLength -gt 0 -and $encodedLength -lt $file.Length -and
                    $saving -ge $MinSavingPercent -and (Repair-EncodedColourTransfer $video $encodedFile $jobDirectory $encodedLength)) {
                $encodedLength = [IO.FileInfo]::new($encodedFile).Length
                $saving = 100 * (1 - ($encodedLength / [double]$file.Length))
            }
            if ($encodedLength -le 0) { throw 'The encoder produced an empty output.' }
            if (-not $job.ContainerCopy -and ($saving -lt $MinSavingPercent -or $encodedLength -ge $file.Length)) {
                $journal['State'] = 'Skipped'; $journal['Reason'] = 'Insufficient saving'; Save-Journal $journal $jobDirectory
                Write-Log ('SKIP: saving {0:N1}% is below the required {1:N1}%, or the original-size cap was reached. {2}' -f $saving, $MinSavingPercent, $Path)
                Add-VideoResult $journal 'Skipped' 'Insufficient saving'
                if ($job.Mode -ne 'Move') { Close-StagedInput $job; Remove-LocalFiles $jobDirectory $stageNames }
                $script:Counts.Skipped++; $job['Skipped'] = $true; $job['EncodeDone'] = $true; $job['PublishDone'] = $true
                if ($job.Mode -eq 'Move') { Restore-MovedOriginal $job }
                return
            }
            $encodedPin = [IO.FileStream]::new($encodedFile, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
            $repairNames = @()
            try {
                if ($encodedPin.Length -ne $encodedLength) { throw 'The encoded file changed before validation. Original retained.' }
                $encodedProbe = Read-Probe $encodedFile $jobDirectory 'output-probe'
                # Use the settings recorded against this exact staged encoding. A
                # later recovery verifies the resulting hash rather than applying
                # newly selected dimensions to an older validated transaction.
                Assert-Streams $probe $encodedProbe $journal['Settings'] -CopiedStreams:$job.ContainerCopy -InputFile $inputFile -OutputFile $encodedFile
                Write-Log 'Fully decoding the local output to check video and audio errors...'
                Test-RunControl
                try {
                    $decodeProgress = Invoke-OutputDecode $encodedFile $jobDirectory 'decode' $job.Duration
                }
                catch {
                    if ($script:StopRequested -or $Limit -gt 0 -or
                            (-not $job.ContainerCopy -and $script:Advanced.audio_mode -ne 'copy')) { throw }
                    $damagedTrack = Get-DamagedAc3Stream $_ $encodedProbe $encodedFile $jobDirectory
                    if (-not $damagedTrack) { throw }
                    $repairNames = @(Get-Ac3RepairNames ([IO.Path]::GetFileName($encodedFile)))
                    $candidate = Join-Path $jobDirectory $repairNames[0]
                    Remove-LocalFiles $jobDirectory $repairNames
                    try {
                        Repair-EncodedAc3 $job $damagedTrack $candidate $encodedLength
                        $encodedPin.Dispose(); $encodedPin = $null
                        $encodedPin = [IO.FileStream]::new($candidate, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
                        $encodedLength = $encodedPin.Length
                        $saving = 100 * (1 - ($encodedLength / [double]$file.Length))
                        if ($encodedLength -le 0 -or (-not $job.ContainerCopy -and
                                ($saving -lt $MinSavingPercent -or $encodedLength -ge $file.Length))) {
                            throw 'The repaired output does not meet the selected size limit.'
                        }
                        $repairedProbe = Read-Probe $candidate $jobDirectory 'output-probe'
                        Assert-Streams $probe $repairedProbe $journal['Settings'] -CopiedStreams:$job.ContainerCopy -InputFile $inputFile -OutputFile $candidate
                        Assert-Ac3RepairTiming $damagedTrack $repairedProbe
                        $decodeProgress = Invoke-OutputDecode $candidate $jobDirectory 'audio-repair-decode' $job.Duration
                    }
                    catch {
                        if ($script:StopRequested) { throw }
                        throw "AC-3 audio stream $($damagedTrack['index']) is damaged. Automatic audio recovery could not produce a verified copy. $($_.Exception.Message)"
                    }
                }
                $encodedFrames = Get-FinalFrameCount $encodeProgress
                if ($encodedFrames -le 0 -or $encodedFrames -ne (Get-FinalFrameCount $decodeProgress)) { throw 'Validation failed: encoded/decode frame counts differ.' }
                $video = @(Get-OrdinaryVideo $probe)[0]
                if ($job.ContainerCopy -or $frameFilter -or ($video['nb_frames'] -match '^\d+$' -and [long]$video['nb_frames'] -ne $encodedFrames)) {
                    # Container frame counts may include MP4 edit-list preroll that
                    # is intentionally not displayed. Resolve the discrepancy by
                    # decoding the staged input rather than trusting that metadata.
                    $inputCountArguments = @(Get-VideoInputThreadArguments (Get-BackgroundCodecThreads)) + @('-nostdin', '-hide_banner', '-nostats', '-v', 'error', '-xerror', '-err_detect', 'explode',
                        '-i', $inputFile, '-map', '0:v:0', '-an', '-sn', '-dn')
                    if ($frameFilter) { $inputCountArguments += @('-filter:v:0', $frameFilter) }
                    $inputCountArguments += @('-fps_mode:v:0', 'passthrough', '-progress', 'pipe:1', '-f', 'null', '-')
                    $inputCountLog = Invoke-MediaTool $script:FfmpegExe $inputCountArguments $jobDirectory 'input-decode' -GuardSpace -MediaDuration $job.Duration
                    if ((Get-FinalFrameCount $inputCountLog) -ne $encodedFrames) { throw 'Validation failed: actual decoded input/output frame counts differ.' }
                    Write-Log $(if ($job.ContainerCopy) { 'The input and container copy have the same decoded frame count.' }
                        elseif ($frameFilter) { 'Actual decoded input frame count after the selected frame-rate conversion matches the output.' }
                        else { 'Container frame metadata included non-displayed frames; actual decoded frame counts were verified.' })
                }
                $outputHash = Get-StreamHashValue $encodedPin 'Verifying encoded output'
                if ($repairNames.Count) {
                    if ($job.Mode -ne 'Keep') {
                        $backup = Save-AudioRepairOriginal $job
                        $journal['AudioRepairOriginalBackup'] = $backup
                        Write-Log "Verified original retained in job storage: $backup"
                    }
                    $encodedPin.Dispose(); $encodedPin = $null
                    [IO.File]::Move($candidate, $encodedFile, $true)
                    $journal['AudioRepairStream'] = [int]$damagedTrack['index']
                    Write-Log "AC-3 audio stream $($journal['AudioRepairStream']) recovered and the full output decoded successfully. Sound at damaged frames may be missing or altered." 'WARN'
                }
                $journal['OutputLength'] = $encodedLength; $journal['OutputHash'] = $outputHash
                $journal['ChapterVerificationVersion'] = 1
                $journal['SavingPercent'] = $saving; $journal['State'] = 'Validated'; Save-Journal $journal $jobDirectory
            } finally {
                if ($encodedPin) { $encodedPin.Dispose() }
                if ($repairNames.Count) { Remove-LocalFiles $jobDirectory $repairNames }
            }
        }
    $job['EncodeDone'] = $true
}

function Close-StagedInput([hashtable] $job) {
    if ($job.LocalPin) { $job.LocalPin.Dispose(); $job['LocalPin'] = $null }
}

function Open-LocalOriginalPin([hashtable] $job, [switch] $ReuseLiveVerification) {
    if (-not $job.LocalPin) {
        $job['LocalPin'] = [IO.FileStream]::new($job.inputFile, [IO.FileMode]::Open, [IO.FileAccess]::Read,
            [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
    }
    if ($ReuseLiveVerification -and $job['LocalVerifiedPin'] -and
            [object]::ReferenceEquals($job['LocalVerifiedPin'], $job.LocalPin) -and
            $job['LocalVerifiedHash'] -ceq $job.journal['SourceHash'] -and
            $job.LocalPin.Length -eq [long]$job.journal['SourceLength']) {
        $job.LocalPin.Position = 0
        return
    }
    $job.LocalPin.Position = 0
    if ($job.LocalPin.Length -ne [long]$job.journal['SourceLength'] -or
            (Get-StreamHashValue $job.LocalPin 'Verifying protected local original') -ne $job.journal['SourceHash']) {
        throw "Local original failed verification. Retain it and its journal for review: $($job.inputFile)"
    }
    $job['LocalVerifiedPin'] = $job.LocalPin
    $job['LocalVerifiedHash'] = $job.journal['SourceHash']
    $job.LocalPin.Position = 0
}

function Move-VideoOriginal([hashtable] $job) {
    if ($job.PublishedExisting) { $job['MoveDone'] = $true; return }
    Open-LocalOriginalPin $job -ReuseLiveVerification
    $journal = $job.journal
    $handle = [VideoLibraryDiskSpace]::OpenForVerifiedDelete($job.Path); $source = $null
    try {
        $source = [IO.FileStream]::new($handle, [IO.FileAccess]::Read, 4MB, $false)
        if ($source.Length -ne [long]$journal['SourceLength'] -or
                (Get-StreamHashValue $source 'Verifying source original before local move') -ne $journal['SourceHash']) {
            throw 'Source original changed after staging; move refused.'
        }
        Assert-Original $job.Path $journal
        $journal['LocalOriginalOnly'] = $true; $journal['MoveStatus'] = 'Pending'; $journal['State'] = 'MovePending'
        Save-Journal $journal $job.jobDirectory
        Test-RunControl
        # MOVE_SOURCE_DELETE: intent and verified local original are durable first.
        $disposition = [VideoLibraryDiskSpace+FileDisposition]::new(); $disposition.DeleteFile = $true
        if (-not [VideoLibraryDiskSpace]::SetFileInformationByHandle($handle, 4, [ref]$disposition, 1)) {
            throw [ComponentModel.Win32Exception]::new([Runtime.InteropServices.Marshal]::GetLastWin32Error(), 'Cannot remove the verified source original; it is retained.')
        }
    }
    finally { if ($source) { $source.Dispose() }; $handle.Dispose() }
    # MOVE_SOURCE_DELETED: crash recovery uses the preceding MovePending journal.
    $journal['MoveStatus'] = 'Moved'; $journal['State'] = 'Moved'; Save-Journal $journal $job.jobDirectory
    $job['MoveDone'] = $true
    Write-Log "Original moved to verified local storage: $($job.inputFile)"
}

function Test-RestoreTemporary([hashtable] $job, [string] $Path) {
    $legacy = $job.Path + '.codex-restore-' + $job.id.Substring(0, 16) + '.partial'
    if ($Path.Equals($legacy, [StringComparison]::OrdinalIgnoreCase)) { return $true }
    if (-not [IO.Path]::IsPathFullyQualified($Path)) { return $false }
    $full = [IO.Path]::GetFullPath($Path)
    return [IO.Path]::GetDirectoryName($full).Equals([IO.Path]::GetDirectoryName($job.Path), [StringComparison]::OrdinalIgnoreCase) -and
        [IO.Path]::GetFileName($full) -cmatch '^\.video-restore-[0-9a-f]{32}\.partial$'
}

function Complete-MoveReturn([hashtable] $job, [switch] $OriginalRestored) {
    $repairPin = if (-not $OriginalRestored) { Open-RepairBackup $job.journal $job.jobDirectory }
    try {
    $journal = $job.journal
    # The normal transaction holds the exact verified read-only pin from
    # before source deletion through publication. Recovery takes a fresh read.
    Open-LocalOriginalPin $job -ReuseLiveVerification
    if (-not $OriginalRestored -and $job.output -ine $job.Path -and [IO.File]::Exists($job.Path)) {
        throw 'Source path reappeared after container publication; both source-side files and the local original are retained for review.'
    }
    $returnPath = if ($OriginalRestored) { $job.Path } else { $job.output }
    $returned = [IO.FileStream]::new($returnPath, [IO.FileMode]::Open, [IO.FileAccess]::Read,
        [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
    try {
        $expectedHash = if ($OriginalRestored) { $journal['SourceHash'] } else { $journal['OutputHash'] }
        $expectedLength = if ($OriginalRestored) { [long]$journal['SourceLength'] } else { [long]$journal['OutputLength'] }
        if ($returned.Length -ne $expectedLength -or (Get-StreamHashValue $returned 'Verifying returned media before releasing local original') -ne $expectedHash) {
            throw "Returned media differs from the journal. Protected local original retained: $($job.inputFile)"
        }
        if (-not $OriginalRestored -and $journal['ChapterVerificationVersion'] -ne 1) {
            Assert-GlobalMetadata (Read-Probe $job.inputFile $job.jobDirectory 'input-probe') (Read-Probe $returnPath $job.jobDirectory 'output-probe')
            $journal['ChapterVerificationVersion'] = 1
        }
        foreach ($temporary in @($job.remoteTemporary, $journal['RestorePath'])) {
            if ($temporary -and [IO.File]::Exists($temporary)) {
                $expectedOutputTemporary = $job.output + '.codex-' + $job.id.Substring(0, 16) + '.partial'
                if ($temporary -ne $expectedOutputTemporary -and -not (Test-RestoreTemporary $job ([string]$temporary))) { throw 'Unexpected temporary path; local original retained.' }
                $transfer = Get-RecordedTransfer $job -Restore:($temporary -ine $expectedOutputTemporary)
                try {
                    Clear-RecordedTransfer $transfer
                }
                catch {
                    if ($script:StopRequested -and -not $script:Restoring) { throw }
                    if ($journal[$transfer.IdentityField]) {
                        throw ("The return is verified. An interrupted transfer still needs cleanup, so its local staging remains available for retry. " + $_.Exception.Message)
                    }
                    Write-Log ("The return is verified. A remaining temporary was preserved for review: $temporary. " + $_.Exception.Message) 'WARN'
                }
            }
        }
        $journal['LocalOriginalOnly'] = $false
        $journal['ReturnPending'] = $false
        $journal['MoveStatus'] = if ($OriginalRestored) { 'Restored' } else { 'Returned' }
        $journal['State'] = if ($OriginalRestored) { $(if ($journal['RestoreFinalState'] -eq 'Skipped') { 'Skipped' } else { 'Restored' }) } else { 'Complete' }
        $journal['OriginalDeleted'] = -not $OriginalRestored
        Save-Journal $journal $job.jobDirectory
        $job.LocalPin.Dispose(); $job['LocalPin'] = $null
        Remove-LocalFiles $job.jobDirectory $job.stageNames
        if (-not $OriginalRestored) { Remember-CompletedOutput $journal }
        if ($OriginalRestored) { Write-Log "Original restored without recompression: $($job.Path)" }
        else { Add-ReplacementResult $journal; Write-Log "COMPRESSED FILE RETURNED: $($job.output)" }
    }
    finally { $returned.Dispose() }
    } finally { if ($repairPin) { $repairPin.Dispose() } }
}

function Restore-MovedOriginal([hashtable] $job) {
    if (-not $job.journal -or -not $job.journal['LocalOriginalOnly']) { return }
    # Record the decision before opening local files or contacting the source share.
    $job.journal['RestoreRequested'] = $true
    $job.journal['ReturnPending'] = $true
    Save-Journal $job.journal $job.jobDirectory
    $wasRestoring = $script:Restoring; $wasPhase = $script:CurrentPhase; $script:Restoring = $true; $script:CurrentPhase = 'Restore'
    try {
        Open-LocalOriginalPin $job
        $journal = $job.journal
        $allowPublishedReturn = $script:Extensions.Contains([IO.Path]::GetExtension($job.Path))
        if ($allowPublishedReturn -and $job.output -ine $job.Path -and [IO.File]::Exists($job.output) -and $journal['OutputHash'] -and
                $journal['State'] -in 'Publishing', 'MovePublishing', 'MovePublished', 'Complete' -and
                [IO.FileInfo]::new($job.output).Length -eq [long]$journal['OutputLength'] -and (Get-FileHashValue $job.output) -eq $journal['OutputHash']) {
            if ([IO.File]::Exists($job.Path)) { throw 'Source path reappeared after container publication; both source-side files and the local original are retained for review.' }
            Complete-MoveReturn $job; return
        }
        if ([IO.File]::Exists($job.Path)) {
            $existingHash = Get-FileHashValue $job.Path
            if ($existingHash -eq $journal['SourceHash']) { Complete-MoveReturn $job -OriginalRestored; return }
            if ($allowPublishedReturn -and $job.output -ieq $job.Path -and $journal['OutputHash'] -and $existingHash -eq $journal['OutputHash'] -and $journal['State'] -in 'Publishing', 'MovePublishing', 'MovePublished', 'Complete') {
                Complete-MoveReturn $job; return
            }
            throw "Source path reappeared with different content; it will not be overwritten. Local original: $($job.inputFile)"
        }
        $sourceDirectory = [IO.Path]::GetDirectoryName($job.Path)
        if (-not [IO.Directory]::Exists($sourceDirectory)) { throw "Source folder is unavailable. Local original retained: $($job.inputFile)" }
        if (-not $journal['RestorePath']) { $journal['RestorePath'] = Join-Path $sourceDirectory ('.video-restore-' + [Guid]::NewGuid().ToString('N') + '.partial') }
        $restoreTemporary = [string]$journal['RestorePath']
        if (-not (Test-RestoreTemporary $job $restoreTemporary)) { throw 'Unexpected restore path; no files changed.' }
        if ($journal['State'] -eq 'Skipped' -or $job.Skipped) { $journal['RestoreFinalState'] = 'Skipped' }
        $journal['State'] = 'RestorePending'; $journal['ReturnPending'] = $true; Save-Journal $journal $job.jobDirectory
        $reserve = if ([IO.Path]::GetPathRoot($sourceDirectory).Equals([IO.Path]::GetPathRoot($script:WorkRoot), [StringComparison]::OrdinalIgnoreCase)) { $script:ReserveBytes } else { 0L }
        Copy-RecordedTransfer (Get-RecordedTransfer $job -Restore) $reserve
        if ((Get-FileHashValue $restoreTemporary) -ne $journal['SourceHash']) { throw 'Original restoration failed SHA-256 readback.' }
        [IO.File]::SetLastWriteTimeUtc($restoreTemporary, [DateTime]::new([long]$journal['SourceWriteTicks'], [DateTimeKind]::Utc))
        [IO.File]::Move($restoreTemporary, $job.Path, $false)
        Complete-MoveReturn $job -OriginalRestored
    }
    finally { $script:Restoring = $wasRestoring; $script:CurrentPhase = $wasPhase }
}

function Publish-MovedVideo([hashtable] $job) {
    if ($job.PublishedExisting) {
        # A completed move has no local original left; verify its final output only.
        $returned = [IO.FileStream]::new($job.output, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
        try {
            if ($returned.Length -ne [long]$job.journal['OutputLength'] -or (Get-StreamHashValue $returned 'Verifying completed moved result') -ne $job.journal['OutputHash']) { throw 'Completed moved output has changed.' }
            Add-VideoResult $job.journal 'Replaced'; $job['PublishDone'] = $true; return
        }
        finally { $returned.Dispose() }
    }
    if ($job.Skipped) { $job['PublishDone'] = $true; return }
    $journal = $job.journal
    if (-not $journal['LocalOriginalOnly']) { throw 'Move journal does not protect a local original; publication refused.' }
    if ([IO.File]::Exists($job.Path)) { throw 'Source path reappeared; moved result will not overwrite it.' }
    if ([IO.File]::Exists($job.output) -or [IO.Directory]::Exists($job.output)) { throw 'Destination path appeared; moved result will not overwrite it.' }
    $journal['State'] = 'MovePublishing'; $journal['ReturnPending'] = $true; Save-Journal $journal $job.jobDirectory
    $directory = [IO.Path]::GetDirectoryName($job.output)
    if (-not [IO.Directory]::Exists($directory)) { throw 'Output destination is unavailable; protected local originals retained.' }
    $reserve = if ([IO.Path]::GetPathRoot($directory).Equals([IO.Path]::GetPathRoot($script:WorkRoot), [StringComparison]::OrdinalIgnoreCase)) { $script:ReserveBytes } else { 0L }
    Copy-RecordedTransfer (Get-RecordedTransfer $job) $reserve
    if ((Get-FileHashValue $job.remoteTemporary) -ne $journal['OutputHash']) { throw 'Moved compressed output failed returned SHA-256 readback.' }
    Test-RunControl
    # MOVE_RETURN_COMMIT: never overwrite a new file at the original pathname.
    [IO.File]::Move($job.remoteTemporary, $job.output, $false)
    $journal['State'] = 'MovePublished'; Save-Journal $journal $job.jobDirectory
    Complete-MoveReturn $job
    if (Test-BatchResultScope $journal) { $script:Counts.Published++ }
    $job['PublishDone'] = $true
}

function Publish-VideoJob([hashtable] $job) {
    if ($job.Mode -eq 'Move') { Publish-MovedVideo $job; return }
    Close-StagedInput $job
    $Path = $job.Path; $journal = $job.journal; $output = $job.output; $jobDirectory = $job.jobDirectory
    $stageNames = $job.stageNames; $encodedFile = $job.encodedFile; $remoteTemporary = $job.remoteTemporary
    if ($job.Skipped) { $job['PublishDone'] = $true; return }
    if ($job.PublishedExisting) {
        if ($job.Mode -eq 'Replace') { Complete-Replacement $journal $jobDirectory $stageNames }
        else { Complete-Published $Path $output $journal $jobDirectory $stageNames }
        $job['PublishDone'] = $true; return
    }
    Assert-Original $Path $journal -VerifyHash:($job.Mode -eq 'Keep')
    $outputDirectory = [IO.Path]::GetDirectoryName($output); [void][IO.Directory]::CreateDirectory($outputDirectory)
    if (($job.Mode -eq 'Keep' -or $output -ine $Path) -and ([IO.File]::Exists($output) -or [IO.Directory]::Exists($output))) { throw 'Output appeared during processing; refusing to overwrite it.' }
    $journal['State'] = 'Publishing'; Save-Journal $journal $jobDirectory
    $targetReserve = if ([IO.Path]::GetPathRoot($outputDirectory).Equals([IO.Path]::GetPathRoot($script:WorkRoot), [StringComparison]::OrdinalIgnoreCase)) { $script:ReserveBytes } else { 0L }
    Copy-RecordedTransfer (Get-RecordedTransfer $job) $targetReserve
    if ((Get-FileHashValue $remoteTemporary) -ne $journal['OutputHash']) { throw 'Returned output failed SHA-256 readback; original retained.' }
    Assert-Original $Path $journal
    if ($job.Mode -eq 'Replace') {
        if ($output -ine $Path) {
            Assert-Original $Path $journal -VerifyHash
            $journal['State'] = 'ContainerPublishing'; Save-Journal $journal $jobDirectory
            Test-RunControl
            # CONTAINER_RETURN_COMMIT: original retained; final pathname never overwritten.
            [IO.File]::Move($remoteTemporary, $output, $false)
            $journal['State'] = 'ContainerPublished'; Save-Journal $journal $jobDirectory
            Complete-Replacement $journal $jobDirectory $stageNames
            $script:Counts.Published++; $job['PublishDone'] = $true; return
        }
        if (-not $journal['BackupPath']) { $journal['BackupPath'] = $Path + '.codex-original-' + [Guid]::NewGuid().ToString('N') + '.backup' }
        if ([IO.File]::Exists($journal['BackupPath'])) { throw 'Transaction backup already exists; recovery/review is required before replacement.' }
        # Deny writes while checking the actual original immediately before commit.
        # Delete sharing permits atomic replacement; the backup hash still detects
        # an unrelated rename/replacement of this pathname during the transaction.
        $unchanged = [IO.FileStream]::new($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read,
            ([IO.FileShare]::Read -bor [IO.FileShare]::Delete), 4MB, [IO.FileOptions]::SequentialScan)
        try {
            if ($unchanged.Length -ne [long]$journal['SourceLength'] -or
                    (Get-StreamHashValue $unchanged 'Checking original before atomic replacement') -ne $journal['SourceHash']) {
                throw 'Original changed since staging; same-name replacement refused.'
            }
            Assert-Original $Path $journal
            $journal['State'] = 'Replacing'; Save-Journal $journal $jobDirectory
            # ATOMIC_REPLACE: no delete-first or rename fallback is permitted.
            [IO.File]::Replace($remoteTemporary, $Path, $journal['BackupPath'], $false)
        }
        finally { $unchanged.Dispose() }
        $journal['State'] = 'Replaced'; Save-Journal $journal $jobDirectory
        Complete-Replacement $journal $jobDirectory $stageNames
    }
    else {
        [IO.File]::Move($remoteTemporary, $output, $false)
        $journal['State'] = 'Published'; Save-Journal $journal $jobDirectory
        Complete-Published $Path $output $journal $jobDirectory $stageNames
    }
    $script:Counts.Published++; $job['PublishDone'] = $true
}

function Invoke-VideoBatch([Collections.Generic.List[hashtable]] $Jobs, [string] $Directory) {
    if ($Jobs.Count -eq 0) { return }
    foreach ($job in $Jobs) {
        if ($script:StopBatch) { break }
        $one = [Collections.Generic.List[hashtable]]::new(); $one.Add($job)
        $script:Batch = @{ Id = [Guid]::NewGuid().ToString('N'); Jobs = $one; Directory = $Directory }
        $script:CurrentJob = $job; $script:CurrentPhase = ''; $script:ActiveProgress = $null
        $job['ProgressWorkDone'] = @{}
        $aborted = $false; $failureCounted = $false; $resultStart = $script:Results.Count; $transactionTimer = [Diagnostics.Stopwatch]::StartNew()
        $transactionBudgetRevision = if (Get-Variable -Scope Script -Name CpuBudgetRevision -ErrorAction SilentlyContinue) { $script:CpuBudgetRevision } else { 0 }
        $job['ProcessingCpuBudgetRevision'] = $transactionBudgetRevision
        $script:CurrentTransactionTimer = $transactionTimer; $script:TransactionPauseStart = $script:PausedSeconds
        Write-ProgressEvent 'BatchStarted' @{ InputBytes = [long]$job.file.Length; Operation = 'Processing one video' }
        try {
            if ($DryRun) { Write-Log 'PREVIEW: this video would be staged, encoded, checked and returned before the next video starts.'; continue }
            $phases = if ($MoveOriginals) { @('Stage', 'Move', 'Encode', 'Publish') } else { @('Stage', 'Encode', 'Publish') }
            foreach ($phase in $phases) {
                Test-RunControl -Boundary
                $script:CurrentPhase = $phase; $script:ActiveProgress = $null
                Write-ProgressEvent 'PhaseStarted'
                switch ($phase) { 'Stage' { Stage-VideoJob $job }; 'Move' { Move-VideoOriginal $job }; 'Encode' { Encode-VideoJob $job }; 'Publish' { Publish-VideoJob $job } }
                $fileRemaining = Get-BatchSecondsRemaining -CurrentFileOnly -AsDetails
                $runRemaining = Get-BatchSecondsRemaining -AsDetails
                Write-ProgressEvent 'FilePhaseCompleted' @{ File = $job.Path; Percent = 100; PhasePercent = 100; PhaseSecondsRemaining = 0;
                    FilePercent = $null; FileSecondsRemaining = $fileRemaining.Seconds; BatchPercent = $null; BatchSecondsRemaining = $runRemaining.Seconds;
                    PhaseEtaLowerSeconds = $null; PhaseEtaUpperSeconds = $null; FileEtaLowerSeconds = $null; FileEtaUpperSeconds = $null;
                    BatchEtaLowerSeconds = $null; BatchEtaUpperSeconds = $null; UnknownRemainingPhases = $runRemaining.UnknownPhases }
                Write-ProgressEvent 'PhaseCompleted' @{ Percent = 100 }
            }
        }
        catch {
            # A completed local encode awaiting return is recoverable separately.
            # Do not spend the rest of the batch trying to return the original.
            if (-not $script:StopRequested -and $script:CurrentPhase -eq 'Publish' -and
                    $job.Mode -eq 'Move' -and $job.journal['LocalOriginalOnly']) {
                $job.journal['PublishDeferred'] = $true
                Save-DeferredMoveReturn $job $_.Exception.Message
                $job['ReturnDeferred'] = $true
            }
            if ($job.Mode -eq 'Move' -and $job.journal -and $job.journal['LocalOriginalOnly'] -and -not $job['ReturnDeferred']) {
                $job.journal['RestoreRequested'] = $true
                $job.journal['ReturnPending'] = $true
                Save-Journal $job.journal $job.jobDirectory
            }
            $aborted = $true; $failureCounted = -not $script:StopRequested; Write-JobFailure $job $_
            $record = if ($job.journal) { $job.journal } else { @{ SourcePath = $job.Path; SourceLength = $job.file.Length; OutputLength = 0 } }
            if (-not $script:StopRequested) {
                $reason = if ($job['ReturnDeferred']) { 'Return pending; original and compressed file retained in job storage. ' + $_.Exception.Message } else { $_.Exception.Message }
                Add-VideoResult $record 'Failed' $reason
            }
        }
        finally {
            if ($aborted) {
                if (-not $job['ReturnDeferred'] -and $job.Mode -eq 'Move' -and $job.journal -and $job.journal['LocalOriginalOnly']) {
                    $script:CurrentPhase = 'Restore'
                    try { Restore-MovedOriginal $job }
                    catch {
                        if (-not $failureCounted) { $script:Counts.Failed++; $failureCounted = $true }
                        Save-DeferredMoveReturn $job ("Original return pending: " + $_.Exception.Message)
                        # The initial failure may already have set a network stop.
                        if ($script:SafetyStopReason -in 'Network', 'NetworkOrStorage') {
                            $script:StopBatch = $false; $script:SafetyStopReason = ''
                        }
                    }
                }
                elseif ($job.Mode -ne 'Move') { Close-StagedInput $job; Remove-AbortedCopies $job }
            }
            if ($job.LocalPin) { try { $job.LocalPin.Dispose() } catch { }; $job['LocalPin'] = $null }
            try { Close-VideoSourceGuards $job } catch { }
            $activeSeconds = [Math]::Max(0.0, $transactionTimer.Elapsed.TotalSeconds - ($script:PausedSeconds - $script:TransactionPauseStart))
            $currentBudgetRevision = if (Get-Variable -Scope Script -Name CpuBudgetRevision -ErrorAction SilentlyContinue) { $script:CpuBudgetRevision } else { 0 }
            $sampleEligible = Test-FullEncodingSample $job $aborted ([bool]$DryRun) $transactionBudgetRevision $currentBudgetRevision
            if ($sampleEligible) {
                $script:ObservedInputBytes += [long]$job.file.Length; $script:ObservedProcessingSeconds += $activeSeconds
                if ($job.file.Length -gt 0) {
                    $cost = $activeSeconds / $job.file.Length
                    $script:RecentProcessingCost = if ($script:RecentProcessingCost -gt 0) { 0.75 * $cost + 0.25 * $script:RecentProcessingCost } else { $cost }
                }
            }
            if (-not $aborted) {
                foreach ($result in $script:Results.GetRange($resultStart, $script:Results.Count - $resultStart)) {
                    if ($result['Status'] -in 'Kept', 'Replaced', 'Skipped') {
                        $result['QueueComplete'] = $true
                        $result['ProcessingSeconds'] = $activeSeconds
                        $result['ProcessingSampleEligible'] = [bool]$sampleEligible
                        $result['ProcessingCpuBudgetRevision'] = if ($transactionBudgetRevision -eq $currentBudgetRevision) { $transactionBudgetRevision } else { $null }
                        if (-not $WorkerMode) { Write-VideoResultProgress $result }
                    }
                }
            }
            if ($aborted -and -not $WorkerMode) {
                foreach ($result in $script:Results.GetRange($resultStart, $script:Results.Count - $resultStart)) {
                    if ($result['Status'] -eq 'Failed') { Write-VideoResultProgress $result }
                }
            }
            $script:CompletedFileCount++
            $finishedRun = -not $script:StopBatch -and $script:TotalFileCount -gt 0 -and $script:CompletedFileCount -ge $script:TotalFileCount
            Write-ProgressEvent $(if ($aborted) { 'FileFailed' } else { 'BatchCompleted' }) @{ File = $job.Path; Percent = 100; PhasePercent = 100;
                FilePercent = $(if (-not $aborted) { 100 } else { $null }); FileSecondsRemaining = $(if (-not $aborted) { 0 } else { $null });
                BatchPercent = $(if ($finishedRun) { 100 } else { $null }); BatchSecondsRemaining = $(if ($finishedRun) { 0 } else { $null });
                CompletedFiles = $script:CompletedFileCount; TotalFiles = $script:TotalFileCount; ActiveFiles = 0; FailedFiles = $script:Counts.Failed }
            $script:CurrentJob = $null; $script:Batch = $null; $script:CurrentPhase = ''; $script:ActiveProgress = $null
            $script:CurrentTransactionTimer = $null
            Write-Progress -Id 2 -ParentId 1 -Activity 'Current video' -Completed
            Write-Progress -Id 1 -Activity 'Video transaction' -Completed
        }
    }
}


function Write-WorkspaceCapacityFailure([string] $Path, [long] $Size, [long] $Required, [long] $Available) {
    $reason = 'This video needs {0:N2} GiB of working space. {1:N2} GiB is available above the storage reserve. Free space and retry this video.' -f ($Required / 1GB), ([Math]::Max(0L, $Available) / 1GB)
    Add-VideoResult @{ SourcePath = $Path; SourceLength = $Size; OutputLength = 0 } 'Failed' $reason
    Write-Log ($reason + ' ' + $Path) 'WARN'
    $script:Counts.Failed++
    $script:CompletedFileCount++
}

function Process-SequentialQueue([string[]] $Paths) {
    foreach ($path in $Paths) {
        Test-RunControl -Boundary
        if (Test-DrainBoundary) { break }
        if ($script:StopBatch -or ($Limit -gt 0 -and $script:Counts.Eligible -ge $Limit)) { break }
        if ($script:QueuedSizes.ContainsKey($path)) {
            $script:QueuedBytesRemaining = [Math]::Max(0L, [long]($script:QueuedBytesRemaining - $script:QueuedSizes[$path]))
        }
        $job = Get-VideoJob $path
        if (-not $job) { if ($Limit -eq 0) { $script:CompletedFileCount++ }; continue }
        try {
            if ($MaxBatchGB -gt 0 -and $job.file.Length -gt ($MaxBatchGB * 1GB)) {
                $script:Counts.Failed++
                Add-VideoResult @{ SourcePath = $path; SourceLength = $job.file.Length; OutputLength = 0 } 'Failed' 'Video exceeds the configured active-input size cap.'
                $script:CompletedFileCount++; continue
            }
            $available = (Get-FreeBytes $script:WorkRoot) - $script:ReserveBytes - $script:HeadroomBytes
            if ($job.AdditionalBytes -gt $available) {
                Write-WorkspaceCapacityFailure $path $job.file.Length $job.AdditionalBytes $available
                if ($available -le 0) { $script:StopBatch = $true; $script:SafetyStopReason = 'Storage'; break }
                continue
            }
            $one = [Collections.Generic.List[hashtable]]::new(); $one.Add($job)
            Invoke-VideoBatch $one ([IO.Path]::GetDirectoryName($path))
        }
        finally { Close-VideoSourceGuards $job }
    }
    Test-RunControl
    [void](Test-DrainBoundary)
}

function Read-SelectedRecoveryIds([string] $Path) {
    if (-not [IO.Path]::IsPathFullyQualified($Path)) { throw 'Select recorded recovery jobs using an absolute list path.' }
    Assert-SelectionOrdinaryPath $Path -RequireExisting
    $file = [IO.FileStream]::new($Path,[IO.FileMode]::Open,[IO.FileAccess]::Read,[IO.FileShare]::Read)
    try {
        if ($file.Length -le 0 -or $file.Length -gt 2MB) { throw 'The recovery selection is empty or too large.' }
        $document = [Text.Json.JsonDocument]::Parse($file)
        try {
            $list = $document.RootElement
            if ($list.ValueKind -ne [Text.Json.JsonValueKind]::Array -or $list.GetArrayLength() -lt 1 -or $list.GetArrayLength() -gt 20000) { throw 'Select between 1 and 20,000 recorded jobs.' }
            foreach ($item in $list.EnumerateArray()) {
                if ($item.ValueKind -ne [Text.Json.JsonValueKind]::String) { throw 'Invalid recovery job ID.' }
                $id=$item.GetString()
                if ($id -cnotmatch '^[A-Fa-f0-9]{64}$' -or $script:SelectedRecoveryResults.Contains($id)) { throw 'Invalid or duplicate recovery job ID.' }
                $script:SelectedRecoveryResults[$id]=[ordered]@{ JobId=$id; SourcePath=''; OutputPath=''; Status='NeedsReview'; Reason='The selected journal could not be found in this job storage.' }
            }
        } finally { $document.Dispose() }
    } finally { $file.Dispose() }
}

function Test-RecoverySelection([string] $Path) {
    if (-not $Path) { return $false }
    if ($script:SelectionActive) { return $script:SelectedPaths.Contains($Path) }
    return $Path.Equals($SourcePath,[StringComparison]::OrdinalIgnoreCase) -or
        ($script:RecoverySourceIsDirectory -and $Path.StartsWith($SourcePath.TrimEnd('\')+'\',[StringComparison]::OrdinalIgnoreCase))
}

function Recover-LocalStages {
    if ($DryRun) { return }
    $directories = if ($SelectedRecoveryOnly) { foreach ($id in $script:SelectedRecoveryResults.Keys) { Join-Path $script:JobsRoot $id } }
        else { ,([IO.Directory]::EnumerateDirectories($script:JobsRoot)) }
    foreach ($directory in $directories) {
        if ($SelectedRecoveryOnly) { Test-RunControl }
        $id = [IO.Path]::GetFileName($directory)
        $selectedResult = if ($SelectedRecoveryOnly) { $script:SelectedRecoveryResults[$id] }
        $transactionLock = $null; $recordedLocation = $null; $recoveryJob = $null; $journal = $null; $identified = $false
        try {
            if (-not [IO.Directory]::Exists($directory) -or ([IO.File]::GetAttributes($directory) -band [IO.FileAttributes]::ReparsePoint)) { continue }
            $journalPath = Join-Path $directory 'job.json'
            if (-not [IO.File]::Exists($journalPath)) { continue }
            if ([IO.File]::GetAttributes($journalPath) -band [IO.FileAttributes]::ReparsePoint) { throw 'Recovery journal is a link; all files retained.' }
            $journal = [IO.File]::ReadAllText($journalPath) | ConvertFrom-Json -AsHashtable
            if ($journal['WorkflowVersion'] -ne 2) { if ($SelectedRecoveryOnly) { throw 'Unsupported recovery journal.' }; continue }
            $source = [string]$journal['SourcePath']; $output = [string]$journal['OutputPath']
            if ((Get-JobIdentifier $source $output $journal['Mode']) -ne [IO.Path]::GetFileName($directory)) { throw 'Recovery journal does not match its job identity.' }
            if ($SelectedRecoveryOnly) {
                if ($journal['Language'] -ne 'en-GB' -or $journal['Mode'] -ne 'Move' -or
                    -not [IO.Path]::IsPathFullyQualified($source) -or -not [IO.Path]::IsPathFullyQualified($output) -or
                    -not (Test-ReplacementOutputPath $journal)) { throw 'The selected record is not a recognised move-and-return transaction.' }
                $selectedResult.SourcePath=$source; $selectedResult.OutputPath=$output
                if ($journal['LocalOriginalOnly'] -isnot [bool]) { throw 'The selected journal has no reliable original-location state.' }
                if (-not $journal['LocalOriginalOnly']) {
                    $selectedResult.Status='NoLongerPending'; $selectedResult.Reason='The journal already records that the original is outside job storage.'
                    continue
                }
                if ($journal['ReturnPending'] -isnot [bool] -or $journal['ReturnPending'] -ne $true) {
                    if ($journal.Contains('ReturnPending') -or $journal['State'] -ne 'RestorePending') {
                        throw 'The journal does not record a deferred return.'
                    }
                }
                # Actual source/output parents are the same for move-and-return jobs.
                # Pin and compare the recorded location, never a current UI preference.
                $recordedLocation = [VideoLibraryProjectedDirectory]::FileLocation($source)
                if ($recordedLocation.Overlaps($workTopology)) { throw 'The recorded original overlaps job storage.' }
            }
            $identified = $true
            $extension = [IO.Path]::GetExtension($source).ToLowerInvariant()
            $inputName = 'input' + $extension; $encodedName = 'encoded' + [IO.Path]::GetExtension($output).ToLowerInvariant()
            $stageNames = @($inputName, $encodedName, 'input-probe.stdout.log', 'input-probe.stderr.log', 'output-probe.stdout.log',
                'output-probe.stderr.log', 'encode.stdout.log', 'encode.stderr.log', 'decode.stdout.log', 'decode.stderr.log', 'input-decode.stdout.log', 'input-decode.stderr.log', 'first-pass.stdout.log', 'first-pass.stderr.log', 'colour-repair.mkv', 'colour-repair.stdout.log', 'colour-repair.stderr.log', 'video-pass-0.log', 'video-pass-0.log.mbtree', 'video-pass-0.log.temp', 'video-pass-0.log.mbtree.temp')
            $stageNames += @(Get-Ac3RepairNames $encodedName)
            $hasStages = [IO.File]::Exists((Join-Path $directory $inputName)) -or [IO.File]::Exists((Join-Path $directory $encodedName))
            if ($journal['State'] -in 'Complete', 'Restored', 'Skipped' -and -not $journal['LocalOriginalOnly']) {
                Clear-CompletedMediaLease $journal
                Remember-DistinctName $journal
            }
            if ($journal['Mode'] -in 'Move', 'Replace' -and $journal['State'] -eq 'Complete' -and
                    -not $journal['LocalOriginalOnly'] -and -not $hasStages -and -not [IO.File]::Exists([string]$journal['BackupPath'])) {
                Remember-CompletedOutput $journal
                continue
            }
            if ($journal['Mode'] -eq 'Move') {
                if (-not $journal['LocalOriginalOnly'] -and -not $hasStages) {
                    continue
                }
                $isRecoverable = $journal['LocalOriginalOnly'] -or $journal['State'] -in 'Complete', 'Restored', 'Skipped'
                if (-not $isRecoverable) { continue }
                $id = [IO.Path]::GetFileName($directory)
                $expectedTemporary = $output + '.codex-' + $id.Substring(0, 16) + '.partial'
                if (-not (Test-ReplacementOutputPath $journal) -or $journal['TemporaryPath'] -ine $expectedTemporary) { throw 'Unexpected move recovery paths; no files changed.' }
                $recoveryJob = @{ Path = $source; output = $output; id = $id; Mode = 'Move'; journal = $journal; jobDirectory = $directory
                    inputFile = (Join-Path $directory $inputName); encodedFile = (Join-Path $directory $encodedName); stageNames = $stageNames
                    remoteTemporary = $expectedTemporary; LocalPin = $null; Skipped = ($journal['State'] -eq 'Skipped' -or $journal['RestoreFinalState'] -eq 'Skipped') }
                $transactionLock = Open-MediaFileLease ($source + '.codex-compress.lock')
                $journal['MediaLeaseVersion'] = 1
                $recoveryJob['file'] = @{ Length = [long]$journal['SourceLength'] }; $recoveryJob['PublishedExisting'] = $false
                # Recovery participates in the same bounded progress model as admitted jobs.
                $recoveryJob['Promotion'] = $null; $recoveryJob['StageDone'] = $true; $recoveryJob['ReuseInput'] = $true
                $recoveryJob['MoveDone'] = $true; $recoveryJob['EncodeDone'] = $false; $recoveryJob['ReuseOutput'] = $false
                $recoveryJob['PublishDone'] = $false; $recoveryJob['Duration'] = [double]$journal['MediaDuration']
                $script:CurrentJob = $recoveryJob; $script:CurrentPhase = 'Restore'
                $oneRecovery = [Collections.Generic.List[hashtable]]::new(); $oneRecovery.Add($recoveryJob)
                $script:Batch = @{ Id = [IO.Path]::GetFileName($directory); Jobs = $oneRecovery; Directory = [IO.Path]::GetDirectoryName($source) }
                $wasRestoring = $script:Restoring; $script:Restoring = $true
                try {
                    if ($journal['LocalOriginalOnly'] -and $script:Extensions.Contains([IO.Path]::GetExtension($source)) -and $journal['OutputHash'] -and
                            -not $journal['RestoreRequested'] -and
                            ($journal['State'] -eq 'MovePublishing' -or ($journal['State'] -eq 'Validated' -and $journal['PublishDeferred'] -eq $true)) -and
                            -not [IO.File]::Exists($source) -and -not [IO.File]::Exists($output)) {
                        Open-LocalOriginalPin $recoveryJob
                        if ((Get-FileHashValue $recoveryJob.encodedFile) -ne $journal['OutputHash']) { throw 'Retained compressed output failed verification.' }
                        Publish-MovedVideo $recoveryJob
                    }
                    elseif ($journal['LocalOriginalOnly']) { Restore-MovedOriginal $recoveryJob }
                    elseif ([IO.File]::Exists($recoveryJob.inputFile)) { Complete-MoveReturn $recoveryJob -OriginalRestored:($journal['State'] -ne 'Complete') }
                    else {
                        $returnedPath = if ($journal['State'] -eq 'Complete') { $output } else { $source }
                        $returned = [IO.FileStream]::new($returnedPath, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
                        try {
                            $expectedHash = if ($journal['State'] -eq 'Complete') { $journal['OutputHash'] } else { $journal['SourceHash'] }
                            if ((Get-StreamHashValue $returned 'Verifying recovered returned media') -ne $expectedHash) { throw 'Returned media changed; recovery staging retained.' }
                            Remove-LocalFiles $directory $stageNames
                        }
                        finally { $returned.Dispose() }
                    }
                }
                finally { $script:Restoring = $wasRestoring; $script:CurrentJob = $null; $script:CurrentPhase = ''; $script:Batch = $null; $script:ActiveProgress = $null }
                if ($journal['State'] -eq 'Restored' -and $journal['RestoreRequested']) {
                    # Do not immediately move the restored original again during this invocation.
                    if ($script:HeldRecoverySources.Add($source) -and -not $RestoreOnly -and (Test-RecoverySelection $source)) {
                        $script:RecoveryActive = $false
                        try {
                            $script:Counts.Examined++
                            Add-VideoResult $journal 'Restored' 'Original restored safely. Resume the batch to process this video.'
                        } finally { $script:RecoveryActive = $true }
                    }
                }
                Write-Log "Recovered moved original/result before starting new work: $source"
                if ($SelectedRecoveryOnly) {
                    $selectedResult.Status='Returned'
                    $selectedResult.Reason=if ($journal['State'] -eq 'Complete') {'The verified compressed file was returned.'} else {'The protected original was restored.'}
                }
                if ($journal['State'] -eq 'Complete' -and $output -ine $source) { [void]$script:RecoveredMissingSources.Add($source) }
                continue
            }
            if ($journal['Mode'] -eq 'Replace') {
                if ($output -ine $source) {
                    if ($journal['State'] -notin 'ContainerPublishing', 'ContainerPublished', 'ContainerDeleting', 'Complete') { continue }
                    if (-not (Test-ReplacementOutputPath $journal) -or $journal['TemporaryPath'] -ine ($output + '.codex-' + ([IO.Path]::GetFileName($directory)).Substring(0, 16) + '.partial')) {
                        throw 'Unexpected container replacement recovery paths; no files changed.'
                    }
                    $transactionLock = Open-MediaFileLease ($source + '.codex-compress.lock')
                    $journal['MediaLeaseVersion'] = 1
                    if (-not [IO.File]::Exists($output) -and $journal['State'] -eq 'ContainerPublishing') {
                        Assert-Original $source $journal -VerifyHash
                        $journal['State'] = 'Validated'; Save-Journal $journal $directory
                        Write-Log "Recovered uncommitted container publication; original remains: $source"; continue
                    }
                    Complete-Replacement $journal $directory $stageNames
                    [void]$script:RecoveredJobs.Add([IO.Path]::GetFileName($directory))
                    Write-Log "Recovered selected-container replacement: $output"; continue
                }
                if ($journal['State'] -notin 'Replacing', 'Replaced', 'BackupVerified', 'Complete') { continue }
                $backup = [string]$journal['BackupPath']; $temporary = [string]$journal['TemporaryPath']
                if ($journal['State'] -eq 'Complete' -and -not $hasStages -and -not [IO.File]::Exists($backup)) { continue }
                if ($output -ine $source -or -not $backup.StartsWith($source + '.codex-original-', [StringComparison]::OrdinalIgnoreCase) -or
                        -not $backup.EndsWith('.backup', [StringComparison]::OrdinalIgnoreCase)) { throw 'Unexpected replacement recovery paths; no files changed.' }
                $transactionLock = Open-MediaFileLease ($source + '.codex-compress.lock')
                $journal['MediaLeaseVersion'] = 1
                if ($journal['State'] -eq 'Replacing') {
                    $sourceHash = if ([IO.File]::Exists($source)) { Get-FileHashValue $source } else { $null }
                    $backupHash = if ([IO.File]::Exists($backup)) { Get-FileHashValue $backup } else { $null }
                    $temporaryHash = if ([IO.File]::Exists($temporary)) { Get-FileHashValue $temporary } else { $null }
                    if ($sourceHash -eq $journal['OutputHash'] -and $backupHash -eq $journal['SourceHash']) {
                        $journal['State'] = 'Replaced'; Save-Journal $journal $directory
                    }
                    elseif ($sourceHash -eq $journal['SourceHash'] -and -not $backupHash -and $temporaryHash -eq $journal['OutputHash']) {
                        $journal['State'] = 'Validated'; Save-Journal $journal $directory
                        Write-Log "Recovered uncommitted replacement; original remains in place: $source"; continue
                    }
                    elseif (-not $sourceHash -and $backupHash -eq $journal['SourceHash'] -and $temporaryHash -eq $journal['OutputHash']) {
                        # ReplaceFile error 1177 may already have moved the original.
                        # Restore without overwrite; preserve encoded temporary for retry.
                        [IO.File]::Move($backup, $source, $false)
                        $journal['State'] = 'Validated'; Save-Journal $journal $directory
                        Write-Log "Restored original from interrupted replacement backup: $source"; continue
                    }
                    else { throw "Ambiguous replacement state. Source, temporary and backup retained for review: $source" }
                }
                Complete-Replacement $journal $directory $stageNames
                [void]$script:RecoveredJobs.Add([IO.Path]::GetFileName($directory))
                Write-Log "Recovered same-name replacement: $source"
            }
            elseif ($journal['Mode'] -eq 'Keep' -and $journal['State'] -in 'Published', 'Complete' -and $hasStages) {
                if ([IO.File]::GetAttributes($source) -band [IO.FileAttributes]::ReparsePoint) { throw 'Keep-original source is a reparse point; staging retained.' }
                $original = [IO.FileStream]::new($source, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
                try {
                if ($original.Length -ne [long]$journal['SourceLength'] -or
                        (Get-StreamHashValue $original 'Verifying retained original before staging cleanup') -ne $journal['SourceHash']) {
                    throw 'Keep-original source could not be verified; full-quality staging retained.'
                }
                Assert-Original $source $journal
                $published = [IO.FileStream]::new($output, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read, 4MB, [IO.FileOptions]::SequentialScan)
                try {
                    if ($published.Length -ne [long]$journal['OutputLength'] -or (Get-StreamHashValue $published 'Verifying recovered copy') -ne $journal['OutputHash']) { throw 'Recovered copy could not be verified; staging retained.' }
                    if ($journal['ChapterVerificationVersion'] -ne 1) {
                        Assert-GlobalMetadata (Read-Probe $source $directory 'input-probe') (Read-Probe $output $directory 'output-probe')
                        $journal['ChapterVerificationVersion'] = 1
                    }
                    $journal['State'] = 'Complete'; Save-Journal $journal $directory
                    Remove-LocalFiles $directory $stageNames
                    Write-Log "Released completed local staging: $source"
                }
                finally { $published.Dispose() }
                }
                finally { $original.Dispose() }
            }
        }
        catch {
            if ($script:StopRequested) { throw }
            $reason = $_.Exception.Message
            $inScope = $SelectedRecoveryOnly -or ($identified -and (Test-RecoverySelection $source))
            if ($inScope) {
                if ($SelectedRecoveryOnly) { $script:Counts.Failed++; $selectedResult.Reason=$reason }
                elseif ($script:HeldRecoverySources.Add($source)) {
                    $script:Counts.Examined++; $script:Counts.Failed++
                    $priorRecovery = $script:RecoveryActive; $script:RecoveryActive = $false
                    try { Add-VideoResult $journal 'Failed' ("Recovery needs review: " + $reason) }
                    finally { $script:RecoveryActive = $priorRecovery }
                }
            } else {
                $notice = "A separate job in storage still needs recovery ($id): $reason"
                $script:RecoveryWarnings.Add($notice); Write-Log $notice 'WARN'
            }
            if ($recoveryJob -and $journal['Mode'] -eq 'Move' -and $journal['LocalOriginalOnly']) {
                Save-DeferredMoveReturn $recoveryJob $reason
                if ($SelectedRecoveryOnly) { $selectedResult.Status='StillPending' }
                continue
            }
            Assert-FreeBytes $script:WorkRoot 0 $script:ReserveBytes
            if ($journal -and $journal['Mode'] -eq 'Move' -and
                    ($journal['LocalOriginalOnly'] -or $journal['State'] -in 'MovePending', 'Moved', 'RestorePending')) { $script:StopBatch = $true }
            Write-Log "Recovery retained files in $directory -- $($_.Exception.Message)" 'ERROR'
        }
        finally {
            if ($recoveryJob -and $recoveryJob.LocalPin) { $recoveryJob.LocalPin.Dispose() }
            if ($transactionLock) { $transactionLock.Dispose() }
            if ($recordedLocation) { $recordedLocation.Dispose() }
        }
    }
}

function Assert-WorkspaceLease([IO.FileStream] $Lease, [string] $Work) {
    if (-not $Lease -or -not $Lease.CanRead -or -not $Lease.CanWrite -or $Lease.SafeFileHandle.IsClosed -or $Lease.SafeFileHandle.IsInvalid -or
            -not [IO.Path]::GetFullPath($Lease.Name).Equals((Join-Path $Work 'compress.lock'), [StringComparison]::OrdinalIgnoreCase)) {
        throw 'An internal worker requires the live parent workspace lease.'
    }
    $exclusive = $true
    foreach ($access in @([IO.FileAccess]::Read, [IO.FileAccess]::Write)) {
        $probe = $null; $denied = $false
        try { $probe = [IO.FileStream]::new($Lease.Name, [IO.FileMode]::Open, $access, ([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete)) }
        catch [IO.IOException] { $denied = ($_.Exception.HResult -band 0xffff) -in 32, 33 }
        finally { if ($probe) { $probe.Dispose() } }
        if (-not $denied) { $exclusive = $false }
    }
    if (-not $exclusive) { throw 'The parent workspace lease is not exclusive; the worker was refused.' }
}

function Read-WorkerProgress([hashtable] $Worker) {
    if (-not [IO.File]::Exists($Worker.Progress)) { return }
    $stream = [IO.FileStream]::new($Worker.Progress, [IO.FileMode]::Open, [IO.FileAccess]::Read, ([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
    try {
        [void]$stream.Seek([long]$Worker.Offset, [IO.SeekOrigin]::Begin)
        $buffer = [byte[]]::new(64KB)
        while (($read = $stream.Read($buffer, 0, $buffer.Length)) -gt 0) {
            $chunk = [byte[]]::new($read); [Array]::Copy($buffer, $chunk, $read); $Worker.Pending.AddRange($chunk)
            if ($Worker.Pending.Count -gt 2MB) { throw 'A worker progress record exceeded its safety limit.' }
        }
        $Worker.Offset = $stream.Position
    }
    finally { $stream.Dispose() }
    if ($Worker.Pending.Count -gt 2MB) { throw 'A worker progress record exceeded its safety limit.' }
    while (($newline = $Worker.Pending.IndexOf([byte]10)) -ge 0) {
        $line = [Text.Encoding]::UTF8.GetString($Worker.Pending.GetRange(0, $newline).ToArray())
        $Worker.Pending.RemoveRange(0, $newline + 1)
        if (-not $line.Trim()) { continue }
        $record = $line | ConvertFrom-Json -AsHashtable
        if ($record['Event'] -eq 'Paused') { $Worker.Paused = $true }
        elseif ($record['Event'] -eq 'Resumed' -or $record['Phase'] -eq 'Restore') { $Worker.Paused = $false }
        if ($record['Phase']) { $Worker.Phase = [string]$record['Phase'] }
        if ($record['Event'] -eq 'Progress') {
            $Worker.Latest = $record
            $Worker.LastProgressTick = [Environment]::TickCount64
            $whole = $record['FilePercent']
            $Worker.Fraction = if ($null -ne $whole -and [double]::IsFinite([double]$whole) -and [double]$whole -ge 0 -and [double]$whole -le 100) { [double]$whole / 100.0 } else { $null }
        }
    }
}

# Progress is diagnostic; the terminal summary remains authoritative. Disable a
# damaged channel once rather than repeatedly reading or accumulating its bytes.
function Read-WorkerProgressSafely([hashtable] $Worker) {
    if ($Worker['ProgressUnavailable']) { return }
    try { Read-WorkerProgress $Worker }
    catch {
        $Worker['ProgressUnavailable'] = $true
        $Worker.Pending.Clear()
        $Worker.Latest = $null; $Worker.Fraction = $null
        $Worker.Paused = $false; $Worker.Phase = 'Unknown'
        try { Write-Log ('Worker progress is unavailable; processing will continue and its final result will be checked. ' + $_.Exception.Message) 'WARN' } catch { }
    }
}

# A throughput observation must describe a newly encoded, complete video in
# one unchanged CPU-budget epoch. Skips, recovered outputs and partial work
# cannot predict the cost of the remaining encoding queue.
function Test-FullEncodingSample([hashtable] $Job, [bool] $Aborted, [bool] $Preview, [long] $InitialRevision, [long] $CurrentRevision) {
    return -not $Aborted -and -not $Preview -and $InitialRevision -eq $CurrentRevision -and
        [bool]$Job['EncodeDone'] -and -not $Job['Skipped'] -and -not $Job['PublishedExisting'] -and
        -not $Job['ReuseOutput'] -and -not $Job['Promotion'] -and -not $Job['ContainerCopy']
}

function Get-ConcurrentSampleBytes([hashtable] $Worker, [Collections.IDictionary] $Summary, [long] $BudgetRevision) {
    if ($Worker['InvocationFailed'] -or $Summary['Status'] -ne 'Complete' -or [long]$Worker['InputBytes'] -le 0) { return 0L }
    foreach ($record in @($Summary['Results'])) {
        if (-not $record -or $record['Status'] -notin 'Kept', 'Replaced' -or $record['QueueComplete'] -ne $true -or
                $record['ProcessingSampleEligible'] -ne $true -or $null -eq $record['ProcessingCpuBudgetRevision']) { continue }
        $revision = 0L
        if (-not [long]::TryParse([string]$record['ProcessingCpuBudgetRevision'], [ref]$revision) -or $revision -ne $BudgetRevision) { continue }
        try {
            $source = [IO.Path]::GetFullPath([string]$record['SourcePath'])
            $expected = [IO.Path]::GetFullPath([string]$Worker['SourcePath'])
            if ([String]::Equals($source, $expected, [StringComparison]::OrdinalIgnoreCase)) { return [long]$Worker['InputBytes'] }
        } catch { continue }
    }
    return 0L
}

function Finish-Worker([hashtable] $Worker) {
    if ($Worker.Finished) { return }
    $sampleBytes = 0L
    # Joining is unconditional and precedes every fallible diagnostic action.
    # No progress/JSON/log/cleanup error may abandon another live transaction.
    try { [void]$Worker.PowerShell.EndInvoke($Worker.Handle) }
    catch { $Worker.InvocationFailed = $true }
    $Worker.Finished = $true
    try {
        Read-WorkerProgressSafely $Worker
        $summary = $null
        if ([IO.File]::Exists($Worker.Summary)) { $summary = [IO.File]::ReadAllText($Worker.Summary) | ConvertFrom-Json -AsHashtable }
        if (-not $summary -or $summary['Language'] -ne 'en-GB') { throw 'A worker ended without a valid terminal summary.' }
        $sampleBytes = Get-ConcurrentSampleBytes $Worker $summary $script:CpuBudgetRevision
        foreach ($key in @($script:Counts.Keys)) { $script:Counts[$key] += [long]$summary['Counts'][$key] }
        foreach ($record in @($summary['Results'])) { if ($record) { $script:Results.Add($record); Write-VideoResultProgress $record } }
        if ($summary['SafetyStop']) { $script:SafetyStopReason = [string]$summary['SafetyCategory']; $script:StopBatch = $true }
        foreach ($path in @($summary['DeferredReturnSources'])) {
            if ($path -is [string] -and $path) { [void]$script:DeferredReturnSources.Add($path) }
        }
        if ($summary['Error'] -and -not $script:RunError) { $script:RunError = [string]$summary['Error'] }
        if ($Worker.InvocationFailed) { throw 'A worker invocation failed despite having a terminal summary.' }
        try {
            if ([IO.File]::Exists($Worker.Log)) { [IO.File]::AppendAllText($script:LogPath, [IO.File]::ReadAllText($Worker.Log), [Text.UTF8Encoding]::new($false)) }
            $known = @('summary-en-GB.json', 'compression-en-GB.log', 'progress-en-GB.jsonl')
            $ordinary = $true
            foreach ($entry in [IO.Directory]::EnumerateFileSystemEntries($Worker.Folder)) {
                if ([IO.Path]::GetFileName($entry) -notin $known -or ([IO.File]::GetAttributes($entry) -band ([IO.FileAttributes]::Directory -bor [IO.FileAttributes]::ReparsePoint))) { $ordinary = $false }
            }
            if ($ordinary) {
                foreach ($name in $known) { $path = Join-Path $Worker.Folder $name; if ([IO.File]::Exists($path)) { [IO.File]::Delete($path) } }
                [IO.Directory]::Delete($Worker.Folder, $false)
            }
        }
        catch {
            try { Write-Log ("Worker diagnostics could not be collected or cleaned up; remaining files were retained. Processing will continue. " + $_.Exception.Message) 'WARN' } catch { }
        }
    }
    catch {
        $script:Counts.Failed++; $script:SafetyStopReason = 'Worker'; $script:StopBatch = $true
        try { Write-Log 'Worker result could not be confirmed. New admission is stopped; remaining recovery data were retained.' 'ERROR' } catch { }
    }
    finally {
        $script:CompletedFileCount++; $script:FinishedInputBytes += $sampleBytes
        try { $Worker.PowerShell.Dispose() } catch { }
    }
}

function Set-PendingRestorationProgress([hashtable] $Details) {
    foreach ($key in @('PhasePercent', 'PhaseSecondsRemaining', 'PhaseEtaLowerSeconds', 'PhaseEtaUpperSeconds',
            'FilePercent', 'FileSecondsRemaining', 'FileEtaLowerSeconds', 'FileEtaUpperSeconds',
            'BatchPercent', 'BatchSecondsRemaining', 'BatchEtaLowerSeconds', 'BatchEtaUpperSeconds', 'KnownRemainingSeconds')) { $Details[$key] = $null }
    $Details['Operation'] = 'Preparing safe restoration'
    $Details['UnknownRemainingPhases'] = @('Restoration')
}

function Get-ConcurrentDisplayProgress([hashtable] $Worker, [long] $BudgetRevision, [switch] $Paused) {
    $details = if ($Worker -and $Worker['Latest']) { $Worker.Latest.Clone() } else { @{} }
    $stale = -not $Worker -or -not $Worker['Latest'] -or
        ($Worker.ContainsKey('LastProgressTick') -and [Environment]::TickCount64 - $Worker.LastProgressTick -ge 15000) -or
        ($null -ne $details['CpuBudgetRevision'] -and [long]$details['CpuBudgetRevision'] -ne $BudgetRevision)
    if ($stale -or $Paused -or ($Worker -and $Worker['Paused'])) {
        # A coordinator heartbeat does not refresh its worker's observations.
        # Keep the last percentage, but never reissue an old ETA as fresh.
        foreach ($key in @('PhaseSecondsRemaining', 'PhaseEtaLowerSeconds', 'PhaseEtaUpperSeconds',
                'FileSecondsRemaining', 'FileEtaLowerSeconds', 'FileEtaUpperSeconds',
                'BatchSecondsRemaining', 'BatchEtaLowerSeconds', 'BatchEtaUpperSeconds', 'KnownRemainingSeconds')) {
            $details[$key] = $null
        }
    }
    return $details
}

function Get-ConcurrentProgressEstimate([object[]] $Workers, [long] $PendingBytes, [double] $Elapsed, [long] $FinishedBytes,
        [long] $BudgetRevision, [switch] $Paused, [switch] $Restoring) {
    $unknown = [Collections.Generic.List[string]]::new(); $remaining = 0.0; $wholeKnown = $true; $percentKnown = $true
    foreach ($worker in $Workers) {
        $latest = $worker.Latest
        if (-not $latest -or $null -eq $latest['BatchSecondsRemaining'] -or
                -not [double]::IsFinite([double]$latest['BatchSecondsRemaining']) -or [double]$latest['BatchSecondsRemaining'] -lt 0 -or
                ($null -ne $latest['CpuBudgetRevision'] -and [long]$latest['CpuBudgetRevision'] -ne $BudgetRevision) -or
                ($worker.ContainsKey('LastProgressTick') -and [Environment]::TickCount64 - $worker.LastProgressTick -ge 15000)) {
            $wholeKnown = $false
            $labels = if ($latest -and $latest['UnknownRemainingPhases']) { @($latest['UnknownRemainingPhases']) } else { @('Remaining stages') }
            foreach ($label in $labels) { if (-not $unknown.Contains([string]$label)) { $unknown.Add([string]$label) } }
        }
        else { $remaining = [Math]::Max($remaining, [double]$latest['BatchSecondsRemaining']) }
        if (-not $latest -or $null -eq $latest['FilePercent'] -or -not [double]::IsFinite([double]$latest['FilePercent'])) { $percentKnown = $false }
    }
    if ($PendingBytes -gt 0 -and -not $Restoring) {
        if ($FinishedBytes -gt 0 -and $Elapsed -gt 0) { $remaining += $PendingBytes * $Elapsed / $FinishedBytes }
        else { $unknown.Add('Queued videos'); $wholeKnown = $false }
    }
    if ($Paused -or $Elapsed -lt 15 -or $Workers.Count -eq 0) { $wholeKnown = $false }
    if (-not [double]::IsFinite($remaining) -or $remaining -ge [int]::MaxValue) { $wholeKnown = $false }
    $seconds = if ($wholeKnown -and $unknown.Count -eq 0) { [int][Math]::Ceiling($remaining) } else { $null }
    $percent = if ($percentKnown -and $null -ne $seconds -and ($Elapsed + $seconds) -gt 0) { [Math]::Min(99.9, 100 * $Elapsed / ($Elapsed + $seconds)) } else { $null }
    return @{ Seconds = $seconds; Percent = $percent; KnownSeconds = $(if ($remaining -ge 0 -and [double]::IsFinite($remaining) -and $remaining -lt [int]::MaxValue) { [int][Math]::Ceiling($remaining) } else { $null }); UnknownPhases = @($unknown.ToArray()) }
}

function Invoke-ConcurrentQueue([string[]] $Paths, [IO.FileStream] $Lease) {
    Assert-WorkspaceLease $Lease $script:WorkRoot
    # File invocation caches a shared script AST in this PowerShell process.
    # Independently parse the same verified source in every pooled worker so
    # concurrent lazy function compilation cannot share optimised local slots.
    $workerSource = [IO.File]::ReadAllText($PSCommandPath, [Text.UTF8Encoding]::new($false, $true))
    $queue = [Collections.Generic.Queue[string]]::new(); foreach ($path in $Paths) { $queue.Enqueue($path) }
    $active = [Collections.Generic.List[hashtable]]::new()
    # The parent validated the entire archive. A worker looks up journals only for
    # its own source (including legacy output and sample layouts). Output aliases
    # for replacements are passed separately through WorkerHistoryJson.
    $archiveBySource = [Collections.Generic.Dictionary[string,Collections.Generic.List[hashtable]]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($record in $script:ArchivedJournals.Values) {
        $key = [IO.Path]::GetFullPath([string]$record['SourcePath'])
        if (-not $archiveBySource.ContainsKey($key)) { $archiveBySource[$key] = [Collections.Generic.List[hashtable]]::new() }
        $archiveBySource[$key].Add($record)
    }
    $pool = [Management.Automation.Runspaces.RunspaceFactory]::CreateRunspacePool(1, $MaxConcurrentFiles)
    $pool.Open()
    $signal = [Threading.CancellationTokenSource]::new()
    $workerRoot = Join-Path $script:RunRoot ('workers-' + [Guid]::NewGuid().ToString('N'))
    [void][IO.Directory]::CreateDirectory($workerRoot)
    $pausedReported = $false; $lastProgress = [DateTime]::MinValue; $timer = [Diagnostics.Stopwatch]::StartNew()
    $script:ConcurrentTimer = $timer
    $script:FinishedInputBytes = 0L
    $pendingBytes = [long]$script:QueuedBytesRemaining
    try {
        while ($queue.Count -gt 0 -or $active.Count -gt 0) {
            try { Test-RunControl }
            catch [OperationCanceledException] { $signal.Cancel() }
            if ($script:StopBatch -or $script:StopRequested) { $signal.Cancel() }
            while (-not $signal.IsCancellationRequested -and -not $script:ControlState['Pause'] -and -not $script:ControlState['StopAfterCurrentVideo'] -and $queue.Count -gt 0 -and $active.Count -lt $MaxConcurrentFiles -and
                    ($Limit -eq 0 -or ($script:Counts.Eligible + $active.Count) -lt $Limit)) {
                try { Test-RunControl } catch [OperationCanceledException] { $signal.Cancel(); break }
                Test-RunControl -Admission
                if ($script:ControlState['StopAfterCurrentVideo']) { break }
                $path = $queue.Peek(); $file = [IO.FileInfo]::new($path)
                if ($script:SelectionActive -and -not $script:SelectedPaths.Contains([IO.Path]::GetFullPath($path))) { throw 'The concurrent queue contains an unselected path; new work is stopped.' }
                $cachedSize = if ($script:QueuedSizes.ContainsKey($path)) { [long]$script:QueuedSizes[$path] } else { 0L }
                if (-not $script:Extensions.Contains([IO.Path]::GetExtension($path))) {
                    $queue.Dequeue() | Out-Null; $pendingBytes -= $cachedSize
                    $script:Counts.Examined++; $script:CompletedFileCount++; Write-UnfinishedInputSkip $path
                    continue
                }
                if (-not $file.Exists) {
                    try { [void][IO.File]::GetAttributes($path) }
                    catch { Write-Log ("Input unavailable; other videos will continue: " + $path + " -- " + $_.Exception.Message) 'WARN' }
                    $queue.Dequeue() | Out-Null; $pendingBytes -= $cachedSize; $script:Counts.Examined++; $script:Counts.Failed++; $script:CompletedFileCount++; Add-VideoResult @{ SourcePath = $path; SourceLength = 0; OutputLength = 0 } 'Failed' 'Selected file is missing or unreadable. Left for review; other videos will continue.'; continue }
                $size = [long]$file.Length; $pendingBytes += $size - $cachedSize; $script:QueuedSizes[$path] = $size
                $historyJson = ''; $knownOutput = $script:CompletedOutputs.ContainsKey([IO.Path]::GetFullPath($path)) -and $ReplaceOriginal
                if ($knownOutput) { $historyJson = ConvertTo-Json -InputObject @($script:CompletedOutputs[[IO.Path]::GetFullPath($path)].ToArray()) -Depth 16 -Compress }
                if (-not $knownOutput -and $MaxBatchGB -gt 0 -and $size -gt ($MaxBatchGB * 1GB)) { $queue.Dequeue() | Out-Null; $pendingBytes -= $size; $script:Counts.Examined++; $script:Counts.Failed++; $script:CompletedFileCount++; Add-VideoResult @{ SourcePath = $path; SourceLength = $size; OutputLength = 0 } 'Failed' 'Video exceeds the configured active-input size cap.'; continue }
                $reserved = 0L; $inputReserved = 0L
                foreach ($worker in $active) { $reserved += [long]$worker.ReservedBytes; $inputReserved += [long]$worker.InputBytes }
                $targetRoot = if ($ReplaceOriginal) { [IO.Path]::GetPathRoot($path) } else { [IO.Path]::GetPathRoot($script:OutputRoot) }
                $factor = if ($targetRoot.Equals([IO.Path]::GetPathRoot($script:WorkRoot), [StringComparison]::OrdinalIgnoreCase)) { 3L } else { 2L }
                $claimedInput = if ($knownOutput) { 0L } else { $size }
                $required = if ($knownOutput) { 64MB } else { $factor * $size + 64MB }
                $available = (Get-FreeBytes $script:WorkRoot) - $script:ReserveBytes - $script:HeadroomBytes
                if (($reserved + $required) -gt $available -or ($MaxBatchGB -gt 0 -and ($inputReserved + $claimedInput) -gt ($MaxBatchGB * 1GB))) {
                    if ($active.Count -gt 0) { break }
                    $queue.Dequeue() | Out-Null; $pendingBytes -= $size; $script:Counts.Examined++
                    Write-WorkspaceCapacityFailure $path $size $required $available
                    if ($available -le 0) { $script:SafetyStopReason = 'Storage'; $script:StopBatch = $true; $signal.Cancel(); break }
                    continue
                }
                $queue.Dequeue() | Out-Null; $pendingBytes -= $size
                $folder = Join-Path $workerRoot ([Guid]::NewGuid().ToString('N')); [void][IO.Directory]::CreateDirectory($folder)
                $summary = Join-Path $folder 'summary-en-GB.json'
                $archiveJson = if ($archiveBySource.ContainsKey([IO.Path]::GetFullPath($path))) {
                    ConvertTo-Json -InputObject @($archiveBySource[[IO.Path]::GetFullPath($path)].ToArray()) -Depth 16 -Compress
                } else { '' }
                $parameters = @{ SourcePath = $path; WorkPath = $script:WorkRoot; OutputPath = $script:SelectedOutputRoot; OutputScope = $script:EffectiveOutputScope; AdvancedEncodingJson = $AdvancedEncodingJson; Container = $Container; SummaryPath = $summary;
                    ControlPath = $ControlPath; RunDirectory = $folder; ExcludePathFile = $ExcludePathFile; OwnerProcessId = $OwnerProcessId; OwnerStartFileTime = $OwnerStartFileTime;
                    CRF = $CRF; Preset = $Preset; Encoder = $Encoder; GPUQuality = $GPUQuality; GPUPreset = $GPUPreset; ProcessingMode = 'sequential'; MaxConcurrentFiles = $MaxConcurrentFiles; Limit = $Limit;
                    ReserveGB = $ReserveGB; MinSavingPercent = $MinSavingPercent; ReplaceOriginal = [bool]$ReplaceOriginal; MoveOriginals = [bool]$MoveOriginals;
                    IncludeEfficientCodecs = [bool]$IncludeEfficientCodecs; OmitAuxiliaryDataTracks = [bool]$OmitAuxiliaryDataTracks; MaxHeight = $MaxHeight; MaxFrameRate = $MaxFrameRate; MaxBatchGB = $MaxBatchGB; FfmpegPath = $script:FfmpegExe; FfprobePath = $script:FfprobeExe;
                    WorkspaceLease = $Lease; WorkerCancellation = $signal; WorkerSourceBase = $script:SourceBase; WorkerHistoryJson = $historyJson; WorkerOutputOwners = $script:OutputDirectoryOwners; WorkerCheckpointJson = $archiveJson; ExpectedSourceJson = $(if ($script:ExpectedSourceStamps.ContainsKey($path)) { @{ SourcePath = $path; Stamp = $script:ExpectedSourceStamps[$path]; HoldReason = $(if($script:ExpectedSourceHolds.ContainsKey($path)){$script:ExpectedSourceHolds[$path]}else{$null}) } | ConvertTo-Json -Depth 8 -Compress } else { '' }); WorkerMode = $true }
                $parameters.WorkerDistinctName = $script:DistinctNames.Contains($path)
                $parameters.WorkerNoSampleLookup = [bool]$ReplaceOriginal -and -not $script:OutputRoot
                if ($RecoveredOriginalExtension) { $parameters.RecoveredOriginalExtension = $RecoveredOriginalExtension }
                $parameters.WorkerCapabilityChecks = $script:CapabilityChecks
                $powershell = [Management.Automation.PowerShell]::Create(); $powershell.RunspacePool = $pool
                [void]$powershell.AddScript($workerSource, $true).AddParameters($parameters)
                $handle = $powershell.BeginInvoke()
                $active.Add(@{ PowerShell = $powershell; Handle = $handle; Folder = $folder; Summary = $summary; Log = (Join-Path $folder 'compression-en-GB.log');
                    Progress = (Join-Path $folder 'progress-en-GB.jsonl'); Offset = 0L; Pending = [Collections.Generic.List[byte]]::new(); Latest = $null; LastProgressTick = [Environment]::TickCount64;
                    Phase = ''; Paused = $false; Fraction = 0.0; SourcePath = $path; InputBytes = $claimedInput; ReservedBytes = $required; InvocationFailed = $false; Finished = $false })
            }
            foreach ($worker in @($active.ToArray())) {
                Read-WorkerProgressSafely $worker
                if ($worker.Handle.IsCompleted) { Finish-Worker $worker; [void]$active.Remove($worker) }
            }
            if ($script:StopBatch) { $signal.Cancel() }
            $restoring = @($active | Where-Object { $_.Phase -eq 'Restore' })
            $allPaused = -not $signal.IsCancellationRequested -and -not $script:StopRequested -and $script:ControlState['Pause'] -and $restoring.Count -eq 0 -and @($active | Where-Object { -not $_.Paused }).Count -eq 0 -and ($active.Count -gt 0 -or $queue.Count -gt 0)
            if ($allPaused -and -not $pausedReported) { $timer.Stop(); Write-ProgressEvent 'Paused'; $pausedReported = $true }
            elseif (-not $allPaused -and $pausedReported) { $timer.Start(); Write-ProgressEvent 'Resumed'; $pausedReported = $false }
            if (([DateTime]::UtcNow - $lastProgress).TotalMilliseconds -ge 250 -or $active.Count -eq 0) {
                $lastProgress = [DateTime]::UtcNow
                $display = if ($restoring.Count -gt 0) { $restoring[0] } elseif ($active.Count -gt 0) { $active[0] } else { $null }
                $details = Get-ConcurrentDisplayProgress $display $script:CpuBudgetRevision -Paused:$allPaused
                $details['ActiveFiles'] = $active.Count; $details['CompletedFiles'] = $script:CompletedFileCount; $details['TotalFiles'] = $script:TotalFileCount; $details['FailedFiles'] = $script:Counts.Failed
                $details['ActiveFileEstimates'] = @($active.ToArray() | ForEach-Object {
                    $latest = $_.Latest
                    $valid = $latest -and $latest['CpuBudgetRevision'] -eq $script:CpuBudgetRevision -and [Environment]::TickCount64 - $_.LastProgressTick -lt 15000
                    @{ File = $_.SourcePath; FileSecondsRemaining = $(if ($valid) { $latest['BatchSecondsRemaining'] } else { $null });
                        TransactionActiveSeconds = $(if ($valid) { $latest['TransactionActiveSeconds'] } else { $null });
                        CanProjectQueuedWork = [bool]($valid -and $latest['CanProjectQueuedWork']) }
                })
                $estimates = @($active.ToArray()); if ($restoring.Count -gt 0) { $estimates = $restoring }
                $estimateElapsed = [Math]::Max(0.0, $timer.Elapsed.TotalSeconds - $script:ConcurrentBudgetStart)
                $estimateBytes = [Math]::Max(0L, $script:FinishedInputBytes - $script:FinishedBytesAtBudgetChange)
                $estimate = Get-ConcurrentProgressEstimate $estimates ([Math]::Max(0L, [long]$pendingBytes)) $estimateElapsed $estimateBytes $script:CpuBudgetRevision -Paused:$allPaused -Restoring:($restoring.Count -gt 0)
                if ($signal.IsCancellationRequested -and $restoring.Count -ne $active.Count) { $estimate.Seconds = $null; $estimate.Percent = $null }
                $finishedRun = $queue.Count -eq 0 -and $active.Count -eq 0 -and -not $script:StopBatch -and $script:CompletedFileCount -ge $script:TotalFileCount
                $details['BatchPercent'] = if ($finishedRun) { 100 } elseif ($null -ne $estimate.Percent -and ($timer.Elapsed.TotalSeconds + $estimate.Seconds) -gt 0) { [Math]::Min(99.9, 100 * $timer.Elapsed.TotalSeconds / ($timer.Elapsed.TotalSeconds + $estimate.Seconds)) } else { $null }
                $details['BatchSecondsRemaining'] = if ($finishedRun) { 0 } else { $estimate.Seconds }
                $details['UnknownRemainingPhases'] = $estimate.UnknownPhases
                $details['KnownRemainingSeconds'] = if ($null -eq $estimate.Seconds -and $null -ne $details['PhaseSecondsRemaining']) { $details['PhaseSecondsRemaining'] } else { $estimate.KnownSeconds }
                $details['ActiveElapsedSeconds'] = $timer.Elapsed.TotalSeconds
                $details['Directory'] = $script:SourceBase
                $details['BatchEtaLowerSeconds'] = $null; $details['BatchEtaUpperSeconds'] = $null
                $details['Phase'] = if ($restoring.Count -gt 0 -or $signal.IsCancellationRequested -and $active.Count -gt 0) { 'Restore' } else { 'Concurrent' }
                if ($signal.IsCancellationRequested -and $active.Count -gt 0 -and $restoring.Count -eq 0) { Set-PendingRestorationProgress $details }
                if (-not $details.ContainsKey('Operation')) { $details['Operation'] = 'Processing videos' }
                foreach ($key in @('Event', 'TimestampUtc', 'Language', 'BatchId', 'BatchFileCount', 'ProgressSequence', 'CpuBudgetRevision', 'ProgressVersion')) { [void]$details.Remove($key) }
                Write-ProgressEvent 'Progress' $details
            }
            if ($active.Count -eq 0 -and $script:ControlState['StopAfterCurrentVideo']) { [void](Test-DrainBoundary); break }
            if (($Limit -gt 0 -and $script:Counts.Eligible -ge $Limit -and $active.Count -eq 0) -or ($signal.IsCancellationRequested -and $active.Count -eq 0)) { break }
            if ($queue.Count -gt 0 -or $active.Count -gt 0) { [Threading.Thread]::Sleep(100) }
        }
    }
    finally {
        $signal.Cancel()
        try {
            foreach ($worker in @($active.ToArray())) {
                try { Finish-Worker $worker }
                catch { $script:Counts.Failed++; $script:SafetyStopReason = 'Worker'; $script:StopBatch = $true }
                finally { [void]$active.Remove($worker) }
            }
        }
        finally {
            try { $pool.Close() } finally { $pool.Dispose(); $signal.Dispose() }
        }
        try { if ([IO.Directory]::Exists($workerRoot) -and @([IO.Directory]::EnumerateFileSystemEntries($workerRoot)).Count -eq 0) { [IO.Directory]::Delete($workerRoot, $false) } } catch { }
    }
}

function Save-RunSummary {
    if (-not $SummaryPath) { return }
    $summary = [ordered]@{ Language = 'en-GB'; WorkflowVersion = 2; SourcePath = $SourcePath; OutputRoot = $script:OutputRoot
        Container = $Container; MaxHeight = $MaxHeight; MaxFrameRate = $MaxFrameRate
        DeferredReturnSources = @($script:DeferredReturnSources)
        RecoveryWarnings = $script:RecoveryWarnings.ToArray(); SelectedRecoveryResults = @($script:SelectedRecoveryResults.Values)
        SelectedPathWhitelistApplied = $script:SelectionActive; SelectedFilesRequested = $(if ($script:SelectionActive) { $script:SelectedPaths.Count } else { $null })
        Status = $(if ($script:StopRequested) { 'Stopped' } elseif ($script:SafetyStopReason -or $script:StopBatch) { 'Failed' } elseif ($script:Counts.Failed) { 'CompleteWithErrors' } elseif ($DryRun) { 'Preview' } else { 'Complete' }); Error = $script:RunError; SafetyStop = [bool]$script:SafetyStopReason; SafetyCategory = $script:SafetyStopReason; StopAfterCurrentVideo = $script:StoppedAfterCurrentVideo; ProcessingMode = $ProcessingMode; Counts = $script:Counts; Results = @($script:Results.ToArray()) }
    $full = [IO.Path]::GetFullPath($SummaryPath); [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($full))
    $temporary = $full + '.new'
    [IO.File]::WriteAllText($temporary, ($summary | ConvertTo-Json -Depth 12), [Text.UTF8Encoding]::new($false))
    [IO.File]::Move($temporary, $full, $true)
}

$lock = $null
$topologyPins = [Collections.Generic.List[IDisposable]]::new()
try {
    # Fail closed on invalid input before any source media or workspace changes.
    if (($OwnerProcessId -gt 0) -ne ($OwnerStartFileTime -gt 0)) { throw 'OwnerProcessId and OwnerStartFileTime must be supplied together.' }
    Test-RunControl
    Read-ExcludedPaths $ExcludePathFile
    if ($SelectedRecoveryOnly) {
        if (-not $RestoreOnly -or -not $ReplaceOriginal -or -not $MoveOriginals -or -not $SelectedRecoveryFile -or -not $WorkPath -or
            $WorkerMode -or $DryRun -or $SourcePath -or $SelectedPathFile -or $WorkerSourceBase -or $OutputPath) { throw 'Recorded returns require an explicit recovery list and job storage in restore-only mode.' }
        Read-SelectedRecoveryIds $SelectedRecoveryFile
    } else {
    if ($SelectedRecoveryFile) { throw 'A recovery job selection cannot be used to start encoding.' }
    if (-not $SourcePath) { $SourcePath = Read-Host 'Source video file or folder (subfolders included)' }
    $SourcePath = $SourcePath.Trim().Trim('"')
    if (-not $SourcePath) { throw 'A source path is required.' }
    $SourcePath = [VideoLibraryProjectedDirectory]::NormalisePath($SourcePath)
    $sourceMissing = -not (Test-Path -LiteralPath $SourcePath)
    if ($sourceMissing) {
        $absoluteSource = [IO.Path]::GetFullPath($SourcePath)
        $source = @{ FullName = $absoluteSource; PSIsContainer = $false; PSProvider = @{ Name = 'FileSystem' }; Attributes = [IO.FileAttributes]::Normal; Extension = [IO.Path]::GetExtension($absoluteSource) }
    }
    else { $source = Get-Item -LiteralPath $SourcePath -Force }
    if ($source.PSProvider.Name -ne 'FileSystem') { throw 'The source must be a filesystem path.' }
    if ($RecoveredOriginalExtension -and ($sourceMissing -or $source.PSIsContainer -or $source.Extension -ine '.mkv' -or
        $ReplaceOriginal -or $MoveOriginals -or $RestoreOnly -or $DryRun -or $Limit -gt 0)) {
        throw 'Recovery compression requires one verified MKV input and separate output.'
    }
    if ($source.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'The source cannot be a reparse point.' }
    $SourcePath = $source.FullName
    $script:RecoverySourceIsDirectory = [bool]$source.PSIsContainer
    Read-SelectedPaths $SelectedPathFile $SourcePath ([bool]$source.PSIsContainer)
    if ($WorkerMode -and $ExpectedSourceJson) {
        $identity = $ExpectedSourceJson | ConvertFrom-Json -AsHashtable
        $identityPath = [IO.Path]::GetFullPath([string]$identity['SourcePath'])
        if (-not $identityPath.Equals([IO.Path]::GetFullPath($SourcePath),[StringComparison]::OrdinalIgnoreCase)) { throw 'Worker source identity differs from its selected video.' }
        $script:ExpectedSourceStamps.Add($identityPath,$identity['Stamp'])
        if (-not [string]::IsNullOrWhiteSpace([string]$identity['HoldReason'])) { $script:ExpectedSourceHolds.Add($identityPath,[string]$identity['HoldReason']) }
    }

    }
    if (-not $WorkPath) {
        $defaultWork = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'EncBy\Job Storage'
        $WorkPath = Read-Host "Local working folder [$defaultWork]"
        if (-not $WorkPath) { $WorkPath = $defaultWork }
    }
    $script:WorkRoot = [VideoLibraryProjectedDirectory]::NormalisePath($WorkPath.Trim().Trim('"'))
    $workDrive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($script:WorkRoot))
    if ($script:WorkRoot.StartsWith('\\') -or $workDrive.DriveType -ne [IO.DriveType]::Fixed) { throw 'WorkPath must be on a local fixed drive, not a network or mapped drive.' }
    if (-not $SelectedRecoveryOnly -and ($SourcePath.Equals($script:WorkRoot, [StringComparison]::OrdinalIgnoreCase) -or
            $SourcePath.StartsWith($script:WorkRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase) -or
            ($source.PSIsContainer -and $script:WorkRoot.StartsWith($SourcePath.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)))) {
        throw 'SourcePath and WorkPath must be separate directory trees.'
    }
    # Reject junctions/symlinks anywhere in the workspace path, even if its drive is local.
    $ancestor = $script:WorkRoot
    while ($ancestor) {
        if ([IO.Directory]::Exists($ancestor) -and ([IO.File]::GetAttributes($ancestor) -band [IO.FileAttributes]::ReparsePoint)) { throw 'WorkPath cannot contain junctions or symbolic links.' }
        $parent = [IO.Path]::GetDirectoryName($ancestor.TrimEnd('\'))
        if ($parent -eq $ancestor) { break }; $ancestor = $parent
    }
    $workTopology = [VideoLibraryProjectedDirectory]::Create($script:WorkRoot); $topologyPins.Add($workTopology)
    if (-not $SelectedRecoveryOnly) {
    $script:SourceBase = if ($source.PSIsContainer) { $SourcePath } else { [IO.Path]::GetDirectoryName($SourcePath) }
    if ($WorkerSourceBase) {
        if (-not $WorkerMode -or -not $WorkspaceLease -or -not [IO.Path]::IsPathFullyQualified($WorkerSourceBase)) { throw 'An internal worker source root requires its parent workspace lease.' }
        $candidateBase = [VideoLibraryProjectedDirectory]::NormalisePath($WorkerSourceBase)
        $relative = [IO.Path]::GetRelativePath($candidateBase, $SourcePath)
        if ($relative -eq '..' -or $relative.StartsWith('..\') -or [IO.Path]::IsPathRooted($relative)) { throw 'Worker source is outside the selected source tree.' }
        $script:SourceBase = $candidateBase
    }
    try {
    $explicitOutput = -not [string]::IsNullOrWhiteSpace($OutputPath)
    if (-not $OutputPath) {
        $baseInfo = [IO.DirectoryInfo]::new($script:SourceBase)
        if (-not $baseInfo.Parent) { throw 'A drive/share root has no suitable sibling output folder. Choose a source folder or specify OutputPath.' }
        $OutputPath = Join-Path $baseInfo.Parent.FullName ($baseInfo.Name + ' - Compressed')
    }
    $script:SelectedOutputRoot = [VideoLibraryProjectedDirectory]::NormalisePath($OutputPath.Trim().Trim('"'))
    $script:OutputRoot = $script:SelectedOutputRoot
    $script:EffectiveOutputScope = if ($explicitOutput) { $OutputScope } else { 'legacy' }
    if ($OutputScope -eq 'source-root' -and $explicitOutput) {
        $leaf = [IO.Path]::GetFileName($script:SourceBase.TrimEnd('\'))
        if (-not $leaf) { throw 'Choose a source below a drive/share root for grouped output.' }
        $script:OutputRoot = Join-Path $script:SelectedOutputRoot $leaf
    }
    if ($script:OutputRoot.Equals($script:SourceBase, [StringComparison]::OrdinalIgnoreCase) -or
            $script:OutputRoot.StartsWith($script:SourceBase.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase) -or
            $script:SourceBase.StartsWith($script:OutputRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase) -or
            $script:OutputRoot.Equals($script:WorkRoot, [StringComparison]::OrdinalIgnoreCase) -or
            $script:OutputRoot.StartsWith($script:WorkRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase) -or
            $script:WorkRoot.StartsWith($script:OutputRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) { throw 'Source, output and working folders must use separate directory trees.' }
    } catch {
        if (-not $ReplaceOriginal) { throw }
        # This location is only a possible source of a previously tested copy.
        # An unusable sample location never blocks actual return-to-source work.
        $script:SelectedOutputRoot=$null; $script:OutputRoot=$null; $script:EffectiveOutputScope='legacy'
    }
    $sourceTopology = [VideoLibraryProjectedDirectory]::Create($script:SourceBase); $topologyPins.Add($sourceTopology)
    if ($WorkerNoSampleLookup) {
        if (-not $WorkerMode -or -not $ReplaceOriginal) { throw 'An optional sample lookup may only be disabled by the replacement worker parent.' }
        $script:SelectedOutputRoot=$null; $script:OutputRoot=$null
    }
    $sourceLocationTopology = $sourceTopology
    if (-not $source.PSIsContainer) { $sourceLocationTopology = [VideoLibraryProjectedDirectory]::FileLocation($SourcePath); $topologyPins.Add($sourceLocationTopology) }
    # Replacement/move work returns beside its original. Its separate-copy
    # preference is unused and must not block recovery when that share is offline.
    $outputTopology = $null; $parentTopology = $null
    if (-not $ReplaceOriginal) {
        $outputTopology = [VideoLibraryProjectedDirectory]::Create($script:OutputRoot); $topologyPins.Add($outputTopology)
        $parentTopology = [VideoLibraryProjectedDirectory]::Create($script:SelectedOutputRoot); $topologyPins.Add($parentTopology)
    }
    if ($sourceLocationTopology.Overlaps($workTopology) -or (-not $ReplaceOriginal -and
            ($sourceTopology.Overlaps($outputTopology) -or $workTopology.Overlaps($outputTopology)))) {
        throw 'Source, output and job storage resolve to overlapping physical directory trees. Choose separate locations; no media was staged or moved.'
    }
    }
    [void][IO.Directory]::CreateDirectory($script:WorkRoot)
    $script:JobsRoot = Join-Path $script:WorkRoot 'jobs'
    [void][IO.Directory]::CreateDirectory($script:JobsRoot)
    if (([IO.File]::GetAttributes($script:JobsRoot) -band [IO.FileAttributes]::ReparsePoint)) { throw 'The jobs directory cannot be a reparse point.' }
    if ($WorkerMode) {
        Assert-WorkspaceLease $WorkspaceLease $script:WorkRoot
    } else {
        if ($WorkspaceLease -or $WorkerCancellation -or $WorkerSourceBase -or $WorkerHistoryJson -or $WorkerCheckpointJson -or $null -ne $WorkerOutputOwners) { throw 'Internal worker parameters cannot be used by an independent run.' }
        $lock = Open-VideoTransactionLease (Join-Path $script:WorkRoot 'compress.lock')
    }
    $runRoot = $script:WorkRoot
    if ($RunDirectory) {
        $runRoot = [IO.Path]::GetFullPath($RunDirectory.Trim().Trim('"'))
        if (-not $runRoot.StartsWith($script:WorkRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase) -or
                $runRoot.Equals($script:JobsRoot, [StringComparison]::OrdinalIgnoreCase) -or
                $runRoot.StartsWith($script:JobsRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
            throw 'RunDirectory must be a separate subfolder of WorkPath, outside jobs.'
        }
        $ancestor = $runRoot
        while ($ancestor -and -not $ancestor.Equals($script:WorkRoot, [StringComparison]::OrdinalIgnoreCase)) {
            if ([IO.File]::Exists($ancestor)) { throw 'RunDirectory contains a file instead of a folder.' }
            if ([IO.Directory]::Exists($ancestor) -and ([IO.File]::GetAttributes($ancestor) -band [IO.FileAttributes]::ReparsePoint)) {
                throw 'RunDirectory cannot contain junctions or symbolic links.'
            }
            $ancestor = [IO.Path]::GetDirectoryName($ancestor.TrimEnd('\'))
        }
        [void][IO.Directory]::CreateDirectory($runRoot)
    }
    $script:RunRoot = $runRoot
    $script:LogPath = Join-Path $runRoot 'compression-en-GB.log'
    $script:ProgressPath = Join-Path $runRoot 'progress-en-GB.jsonl'
    foreach ($runFile in @($script:LogPath, $script:ProgressPath)) {
        if ([IO.File]::Exists($runFile) -and ([IO.File]::GetAttributes($runFile) -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'Run logs cannot be symbolic links.'
        }
    }
    if ($SelectedRecoveryOnly) {
        # A retained compressed output still requires the normal ffprobe
        # metadata check. Original-only restoration needs no media tools.
        $script:FfprobeExe = $FfprobePath
    } else {
        $script:FfmpegExe = @(Get-Command $FfmpegPath -CommandType Application)[0].Source
        $script:FfprobeExe = @(Get-Command $FfprobePath -CommandType Application)[0].Source
    }
    $settings = if ($Encoder -eq 'cpu') { [ordered]@{ Version = $script:EncoderVersion; CRF = $CRF; Preset = $Preset; MinSavingPercent = $MinSavingPercent; IncludeEfficientCodecs = [bool]$IncludeEfficientCodecs } }
        else { [ordered]@{ Version = $script:EncoderVersion; Encoder = $Encoder; GPUQuality = $GPUQuality; GPUPreset = $GPUPreset; MinSavingPercent = $MinSavingPercent; IncludeEfficientCodecs = [bool]$IncludeEfficientCodecs } }
    # Omit the default key so existing unchanged-container samples and journals
    # retain exactly the same settings identity as previous app versions.
    if ($Container -ne 'original') { $settings['Container'] = $Container }
    if ($MaxHeight -gt 0) { $settings['MaxHeight'] = $MaxHeight }
    if ($MaxFrameRate -ne 'original') { $settings['MaxFrameRate'] = $MaxFrameRate }
    if (($script:Advanced | ConvertTo-Json -Compress) -cne $script:DefaultAdvancedJson) { $settings['AdvancedEncoding'] = $script:Advanced }
    if ($OmitAuxiliaryDataTracks) { $settings['OmitAuxiliaryDataTracks'] = $true }
    $script:EncodeSettings = $settings
    $script:SettingsHash = Get-TextHash ($settings | ConvertTo-Json -Compress)
    Write-Log "Language: en-GB. Source: $SourcePath. Local working folder: $script:WorkRoot."
    Write-Log "Output container: $Container. Video codec: $($script:Advanced.video_codec); audio: $($script:Advanced.audio_mode); subtitles and attachments retained."
    Write-Log $(if ($MaxHeight -gt 0) { "Maximum output height: $MaxHeight pixels; smaller sources are retained at their original resolution." } else { 'Output resolution: original dimensions.' })
    Write-Log $(if ($MaxFrameRate -ne 'original') { "Maximum progressive frame rate: $MaxFrameRate fps; lower-rate sources are not increased. Interlaced sources require individual review." } else { 'Frame rate: keep original.' })
    if ($ExcludePathFile) { Write-Log "Exact-path exclusions loaded: $($script:ExcludedPaths.Count). Journal recovery takes priority over new-work exclusions." }
    if ($script:SelectionActive) { Write-Log "Exact-path selections loaded: $($script:SelectedPaths.Count). Journal recovery remains unconditional; only selected paths enter new processing." }
    Write-Log ('Mode: {0}. Reserve: {1:N1} GiB. Minimum saving: {2:N1}%.' -f
        $(if ($DryRun) { 'PREVIEW ONLY' } elseif ($MoveOriginals) { 'MOVE ORIGINALS TO LOCAL STORAGE, THEN RETURN VERIFIED RESULTS' } elseif ($ReplaceOriginal) { 'REPLACE ORIGINALS AFTER VERIFICATION' } else { 'KEEP ORIGINALS (uses extra source storage)' }), $ReserveGB, $MinSavingPercent)
    if (-not $WorkerMode) { try { $script:RecoveryActive = $true; Recover-LocalStages } finally { $script:RecoveryActive = $false } }
    elseif ($WorkerHistoryJson) { foreach ($history in @($WorkerHistoryJson | ConvertFrom-Json -AsHashtable)) { if ($history) { Remember-CompletedOutput $history } } }
    if (-not $WorkerMode -and -not $SelectedRecoveryOnly) { Read-CheckpointHistory }
    elseif ($WorkerCheckpointJson) { foreach ($history in @($WorkerCheckpointJson | ConvertFrom-Json -AsHashtable)) { if ($history) { Add-CheckpointHistory $history } } }
    if (-not $DryRun -and -not $RestoreOnly) { Assert-EncoderCapability @{ pix_fmt = 'yuv420p' } }
    if (-not $SelectedRecoveryOnly) { Publish-RecoveredSelectedResults }
    if ($script:StopBatch) { throw 'Pending moved originals could not be restored. New work is blocked; keep the local working folder and resolve the recorded source path or conflict.' }
    if ($RestoreOnly) {
        if ($SelectedRecoveryOnly) {
            $script:Counts.Failed = @($script:SelectedRecoveryResults.Values | Where-Object { $_.Status -in 'NeedsReview','StillPending' }).Count
        }
        Write-Log 'Original return pass finished. Held videos were not admitted for encoding.'
    } else {
    $recoveredSelectedSource = $sourceMissing -and ($script:RecoveredSelectedPaths.Contains($SourcePath) -or $script:DeferredReturnSources.Contains($SourcePath) -or $script:HeldRecoverySources.Contains($SourcePath))
    $unavailableSelectedSource = $sourceMissing -and -not $recoveredSelectedSource -and
        (-not $script:SelectionActive -or $script:Extensions.Contains($source.Extension))
    if ($unavailableSelectedSource) {
        $script:Counts.Examined++; $script:Counts.Failed++
        Add-VideoResult @{ SourcePath = $SourcePath; SourceLength = 0; OutputLength = 0 } 'Failed' 'Selected file is missing. Left for review; other videos will continue.'
        Write-Log ("Selected file is missing; left for review: " + $SourcePath) 'WARN'
    }
    if ($recoveredSelectedSource) { Write-Log 'The selected source has a recorded recovery outcome. Review any reported failures before retrying.' }
    elseif (-not $unavailableSelectedSource -and ($source.PSIsContainer -or $script:Extensions.Contains($source.Extension))) {
        $queued = if ($script:SelectionActive) { @($script:SelectedOrder.ToArray() | Where-Object { -not $script:RecoveredSelectedPaths.Contains($_) }) } else { @(Get-QueuedVideoPaths $SourcePath ([bool]$source.PSIsContainer)) }
        $queued = @(Get-SelectedQueueOrder $queued)
        $queued = @($queued | Where-Object { -not $script:DeferredReturnSources.Contains($_) -and -not $script:HeldRecoverySources.Contains($_) })
        $queued = @(Get-PreflightedSelection $queued)
        $script:TotalFileCount = if ($Limit -gt 0) { [Math]::Min($Limit, $queued.Count) } else { $queued.Count }
        foreach ($candidate in $queued) {
            $savedSize = if ($script:ExpectedSourceStamps.ContainsKey($candidate)) { $script:ExpectedSourceStamps[$candidate] } else { $null }
            if ($null -ne $savedSize) { $length = [long]$savedSize['bytes'] }
            else {
                try { $length = [long][IO.FileInfo]::new($candidate).Length }
                catch { $length = 0L }
            }
            $script:QueuedSizes[$candidate] = $length; $script:QueuedBytesRemaining += $length
        }
        if ($ProcessingMode -eq 'concurrent' -and -not $WorkerMode -and -not $DryRun) { Invoke-ConcurrentQueue $queued $lock }
        else { Process-SequentialQueue $queued }
    }
    elseif (-not $unavailableSelectedSource) { $script:Counts.Examined++; Write-UnfinishedInputSkip $SourcePath }
    }
    Write-Log ('Summary: examined {0}; encoded {1}; container only {2}; published {3}; originals removed {4}; skipped {5}; failed {6}.' -f
        $script:Counts.Examined, $script:Counts.Encoded, $script:Counts.Remuxed, $script:Counts.Published, $script:Counts.Replaced, $script:Counts.Skipped, $script:Counts.Failed)
    Write-Log "Journal/log retained in $script:WorkRoot. Reuse this folder to resume."
}
catch {
    if (-not $script:StopRequested) { $script:Counts.Failed++; if (-not $script:SafetyStopReason) { $script:SafetyStopReason = Get-SafetyFailureCategory $_; if (-not $script:SafetyStopReason) { $script:SafetyStopReason = 'Run' } } }
    $script:RunError = $_.Exception.Message
    Write-Host "ERROR: $script:RunError" -ForegroundColor Red
}
finally {
    try { Save-RunSummary } catch { $script:Counts.Failed++; Write-Host "Cannot write run summary: $($_.Exception.Message)" }
    if ($lock) { $lock.Dispose() }
    foreach ($topologyPin in $topologyPins) { $topologyPin.Dispose() }
    if (-not $WorkerMode) {
        [VideoLibraryOutputDirectories]::Cleanup($script:OutputDirectoryOwners.ToArray())
        if ([VideoLibraryOutputDirectories]::EvidenceRetirementFailures -gt 0) {
            Write-Log 'WARNING: Some obsolete folder ownership records were retained. Media processing is complete; a later folder cleanup can retry them.'
        }
    }
}
if ($WorkerMode) { return }
if ($script:Counts.Failed -gt 0) { exit 1 }
if ($script:StopRequested) { exit 2 }
exit 0
