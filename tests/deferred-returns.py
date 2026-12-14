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
root = Path(tempfile.mkdtemp(prefix="encby-deferred-return-"))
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

for name in ("first", "second"):
    call([str(tools / "ffmpeg.exe"), "-nostdin", "-v", "error",
          "-filter_threads", "1", "-f", "lavfi", "-i", "testsrc2=size=128x128:rate=6",
          "-frames:v", "12", "-c:v", "libx264", "-threads:v", "1", "-qp", "0",
          str(root / "source" / (name + ".mp4"))])
original = sha(root / "source/first.mp4")
source = engine.read_text(encoding="utf-8-sig")
anchor = "function Copy-Checked([string] $From, [string] $To, [string] $DestinationDirectory, [long] $Reserve, [hashtable] $Transfer = $null) {"
assert source.count(anchor) == 1
injected = root / "engine.ps1"
injected.write_text(source.replace(anchor, anchor + """
    if ($To -like '*first.mkv.codex-*.partial') {
        throw [ComponentModel.Win32Exception]::new(121, 'Generated return timeout')
    }
"""), encoding="utf-8")
control = root / "control.json"
control.write_text(json.dumps({"Pause": False, "Stop": False,
    "CpuBackgroundProcessing": True, "CpuBackgroundCodecThreads": 2}), encoding="utf-8")
summary = root / "summary.json"
arguments = ["-SourcePath", str(root / "source"), "-WorkPath", str(root / "work"),
             "-OutputPath", str(root / "output"), "-Container", "mkv",
             "-ReserveGB", "0", "-MinSavingPercent", "0", "-CRF", "30",
             "-Preset", "ultrafast", "-IncludeEfficientCodecs",
             "-MoveOriginals", "-ReplaceOriginal", "-ControlPath", str(control),
             "-SummaryPath", str(summary), "-FfmpegPath", str(tools / "ffmpeg.exe"),
             "-FfprobePath", str(tools / "ffprobe.exe")]
if "concurrent" in sys.argv:
    arguments.extend(["-ProcessingMode", "concurrent", "-MaxConcurrentFiles", "2"])
call(["pwsh", "-NoProfile", "-File", str(injected), *arguments], expected=1)
report = json.loads(summary.read_text(encoding="utf-8-sig"))
assert report["Status"] == "CompleteWithErrors", report
assert report["SafetyStop"] is False
assert report["Counts"]["Encoded"] == 2 and report["Counts"]["Published"] == 1
assert len(report["DeferredReturnSources"]) == 1
pending = [p for p in (root / "work/jobs").glob("*/job.json")
           if json.loads(p.read_text(encoding="utf-8-sig")).get("LocalOriginalOnly")]
assert len(pending) == 1
job = json.loads(pending[0].read_text(encoding="utf-8-sig"))
assert job["ReturnPending"] is True and job["State"] == "MovePublishing"
assert sha(pending[0].parent / "input.mp4") == original
assert sha(pending[0].parent / "encoded.mkv") == job["OutputHash"]
if "restore-only" in sys.argv:
    # Emulate a failed encode with a protected original and no validated output.
    (pending[0].parent / "encoded.mkv").unlink()
    job["State"] = "RestorePending"
    job["OutputHash"] = ""
    job["OutputLength"] = 0
    pending[0].write_text(json.dumps(job), encoding="utf-8")
    call(["pwsh", "-NoProfile", "-File", str(engine), *arguments, "-RestoreOnly"])
    restoration = json.loads(summary.read_text(encoding="utf-8-sig"))
    assert restoration["Counts"]["Encoded"] == 0, restoration
    assert sha(root / "source/first.mp4") == original
    assert not (root / "source/first.mkv").exists()
    print(json.dumps({"Language": "en-GB", "RestoredProtectedOriginal": True,
                      "EncodedFiles": 0, "SyntheticEvidence": str(root)}))
    sys.exit(0)
# An unsuccessful startup recovery must hold this source and admit a new video.
call([str(tools / "ffmpeg.exe"), "-nostdin", "-v", "error",
      "-filter_threads", "1", "-f", "lavfi", "-i", "testsrc2=size=128x128:rate=6",
      "-frames:v", "12", "-c:v", "libx264", "-threads:v", "1", "-qp", "0",
      str(root / "source/third.mp4")])
call(["pwsh", "-NoProfile", "-File", str(injected), *arguments], expected=1)
retry = json.loads(summary.read_text(encoding="utf-8-sig"))
assert retry["Counts"]["Encoded"] == 1, retry
assert retry["SafetyStop"] is False and len(retry["DeferredReturnSources"]) == 1
assert (root / "source/third.mkv").is_file()
assert sha(pending[0].parent / "input.mp4") == original
# Restart against the real engine. The held output must return without encoding.
# Older RestorePending records are ambiguous. A validated output hash alone
# must never authorise publication, including during an ordinary restart.
if "legacy" in sys.argv:
    legacy = json.loads(pending[0].read_text(encoding="utf-8-sig"))
    for key in ("ReturnPending", "PublishDeferred", "RestoreRequested"):
        legacy.pop(key, None)
    legacy["State"] = "RestorePending"
    pending[0].write_text(json.dumps(legacy), encoding="utf-8")
call(["pwsh", "-NoProfile", "-File", str(engine), *arguments])
report = json.loads(summary.read_text(encoding="utf-8-sig"))
assert report["Counts"]["Encoded"] == 0, report
assert not report["DeferredReturnSources"], report
if "legacy" in sys.argv:
    assert sha(root / "source/first.mp4") == original
    assert not (root / "source/first.mkv").exists()
    print("Restored ambiguous legacy original and did not re-encode it.")
    sys.exit(0)
assert sha(root / "source/first.mkv") == job["OutputHash"]
print(json.dumps({"Language": "en-GB", "TimeoutRetainedOriginal": True,
    "NextVideoConvertedAndReturned": True, "ResumeEncodedFiles": 0,
    "FailedRecoveryAllowsNewVideo": True, "Concurrent": "concurrent" in sys.argv,
    "RetainedOutputReturned": True, "SyntheticEvidence": str(root)}))
