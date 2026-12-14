# Language: en-GB
"""Exercise the real engine with a synthetic return timeout, then resume."""
import ctypes
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

stage = Path(__file__).resolve().parents[2]
engine = stage / "app/assets/Compress-VideoLibrary.ps1"
tools = Path("C:/ProgramData/chocolatey/lib/ffmpeg/tools/ffmpeg/bin")
root = Path(tempfile.mkdtemp(prefix="encby-unavailable-inputs-"))
kernel = ctypes.WinDLL("kernel32", use_last_error=True)
kernel.GetCurrentProcess.restype = ctypes.c_void_p
kernel.SetProcessAffinityMask.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
kernel.SetPriorityClass.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
handle = kernel.GetCurrentProcess()
assert kernel.SetPriorityClass(handle, 0x40)
assert kernel.SetProcessAffinityMask(handle, 3)
env = os.environ.copy()
env["LOCALAPPDATA"] = str(root / "app-data")
env["APPDATA"] = str(root / "roaming")
for name in ("source", "work", "output", "app-data", "roaming"):
    (root / name).mkdir()

def call(command, expected=0):
    result = subprocess.run(command, env=env, capture_output=True, timeout=90,
                            creationflags=subprocess.CREATE_NO_WINDOW | subprocess.IDLE_PRIORITY_CLASS)
    assert result.returncode == expected, result.stderr.decode(errors="replace")[-2000:]
    return result

def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


for name in ("first", "disappears", "bad-encode", "denied", "last"):
    call([str(tools / "ffmpeg.exe"), "-nostdin", "-v", "error", "-filter_threads", "1",
          "-f", "lavfi", "-i", "testsrc2=size=128x128:rate=6", "-frames:v", "12",
          "-c:v", "libx264", "-threads:v", "1", "-qp", "0",
          str(root / "source" / (name + ".mp4"))])
(root / "source/bad-probe.mp4").write_bytes(b"Generated invalid video")
names = ("missing", "first", "disappears", "bad-encode", "bad-probe", "denied", "last")
selected = root / "selected.json"
selected.write_text(json.dumps([str(root / "source" / (name + ".mp4")) for name in names]), encoding="utf-8")
originals = {path.name: sha(path) for path in (root / "source").iterdir()}
text = engine.read_text(encoding="utf-8-sig")
anchor = "function Get-VideoJob([string] $Path) {"
assert text.count(anchor) == 1
text = text.replace(anchor, anchor + """
    if (-not $WorkerMode -and [IO.Path]::GetFileName($Path) -eq 'disappears.mp4' -and [IO.File]::Exists($Path)) { [IO.File]::Delete($Path) }
""")
anchor = "function Invoke-MediaTool([string] $Executable, [string[]] $Arguments, [string] $Directory, [string] $Name, [switch] $GuardSpace, [double] $MediaDuration = 0) {"
assert text.count(anchor) == 1
text = text.replace(anchor, anchor + """
    if ($Name -eq 'encode' -and [IO.Path]::GetFileName($script:CurrentJob.Path) -eq 'bad-encode.mp4') {
        throw [ComponentModel.Win32Exception]::new(121, 'Generated encoder-specific timeout')
    }
""")
anchor = "    $sourceMissing = -not (Test-Path -LiteralPath $SourcePath)"
assert text.count(anchor) == 1
text = text.replace(anchor, """
    if ($WorkerMode -and [IO.Path]::GetFileName($SourcePath) -eq 'disappears.mp4' -and [IO.File]::Exists($SourcePath)) { [IO.File]::Delete($SourcePath) }
""" + anchor)
injected = root / "engine.ps1"
injected.write_text(text, encoding="utf-8")
control = root / "control.json"
control.write_text(json.dumps({"Pause":False,"Stop":False,"CpuBackgroundProcessing":True,"CpuBackgroundCodecThreads":2}), encoding="utf-8")
summary = root / "summary.json"
arguments = ["-SourcePath",str(root / "source"),"-WorkPath",str(root / "work"),
    "-OutputPath",str(root / "output"),"-Container","mkv","-ReserveGB","0",
    "-MinSavingPercent","0","-CRF","30","-Preset","ultrafast","-IncludeEfficientCodecs",
    "-SelectedPathFile",str(selected),"-ControlPath",str(control),"-SummaryPath",str(summary),
    "-FfmpegPath",str(tools / "ffmpeg.exe"),"-FfprobePath",str(tools / "ffprobe.exe")]
if "concurrent" in sys.argv:
    arguments += ["-ProcessingMode","concurrent","-MaxConcurrentFiles","2"]
moving = "move" in sys.argv
if moving:
    arguments += ["-MoveOriginals","-ReplaceOriginal"]
kernel.CreateFileW.argtypes = [ctypes.c_wchar_p,ctypes.c_ulong,ctypes.c_ulong,ctypes.c_void_p,ctypes.c_ulong,ctypes.c_ulong,ctypes.c_void_p]
kernel.CreateFileW.restype = ctypes.c_void_p
kernel.CloseHandle.argtypes = [ctypes.c_void_p]
denied = kernel.CreateFileW(str(root / "source/denied.mp4"),0x80000000,0,None,3,0x80,None)
assert denied not in (None,ctypes.c_void_p(-1).value)
try:
    call(["pwsh","-NoProfile","-File",str(injected),*arguments],expected=1)
finally:
    kernel.CloseHandle(denied)
report = json.loads(summary.read_text(encoding="utf-8-sig"))
assert report["Status"] == "CompleteWithErrors", report
assert report["SafetyStop"] is False, report
assert report["Counts"]["Encoded"] == 2 and report["Counts"]["Published"] == 2, report
assert report["Counts"]["Failed"] == 5, report
assert len([row for row in report["Results"] if row["Status"] == "Failed"]) == 5
live_failures = set()
for log in (root / "work").rglob("progress-en-GB.jsonl"):
    for line in log.read_text(encoding="utf-8-sig").splitlines():
        event = json.loads(line)
        if event.get("Event") == "VideoResult" and event.get("Result",{}).get("Status") == "Failed":
            assert event["Result"]["QueueComplete"] is False
            live_failures.add(event["Result"]["SourcePath"])
assert len(live_failures) == 5, live_failures
output_root = root / ("source" if moving else "output")
for name in ("first","last"):
    output = output_root / (name + ".mkv")
    assert output.is_file(), name
    call([str(tools / "ffmpeg.exe"),"-nostdin","-v","error","-xerror","-threads:v","1",
          "-i",str(output),"-threads:v","1","-f","null","-"])
for name, expected in originals.items():
    path = root / "source" / name
    if name=="disappears.mp4" or moving and name in ("first.mp4","last.mp4"):
        continue
    assert sha(path) == expected, name
print(json.dumps({"Language":"en-GB","Passed":True,"Concurrent":"concurrent" in sys.argv,
    "MoveOriginals":moving,"Completed":2,"FailuresIsolated":5,
    "SuccessfulOutputsFullyDecoded":True,"OtherOriginalsPreserved":True,
    "SyntheticEvidence":str(root)}))
