# Language: en-GB
"""Exercise staged processing against generated media and private temporary job storage."""
import ctypes
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

stage = Path(__file__).resolve().parents[2]
runner = stage / "app/assets/Compress-VideoLibrary.ps1"
tools = Path("C:/ProgramData/chocolatey/lib/ffmpeg/tools/ffmpeg/bin")
root = Path(tempfile.mkdtemp(prefix="encby-processing-review-"))
env = dict(os.environ, APPDATA=str(root / "roaming"), LOCALAPPDATA=str(root / "local"))
for name in ("roaming", "local"):
    (root / name).mkdir()
kernel = ctypes.WinDLL("kernel32", use_last_error=True)
kernel.GetCurrentProcess.restype = ctypes.c_void_p
kernel.SetProcessAffinityMask.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
assert kernel.SetProcessAffinityMask(kernel.GetCurrentProcess(), 3)

def run(command, expected=0):
    result = subprocess.run([str(arg) for arg in command], env=env, capture_output=True,
                            timeout=100, creationflags=subprocess.CREATE_NO_WINDOW | subprocess.IDLE_PRIORITY_CLASS)
    assert result.returncode == expected, (result.returncode, result.stdout[-2200:], result.stderr[-500:])

def digest(data):
    return hashlib.sha256(data).hexdigest()

def job_id(path, target, mode):
    return digest(f"{str(path).upper()}|{str(target).upper()}|{mode}".encode())

def json_write(path, obj):
    path.write_text(json.dumps(obj), encoding="utf-8")

def invoke(folder, arguments, code=0, script=runner, probe=tools / "ffprobe.exe", *, crashed=False):
    summary = folder / "summary.json"
    control = folder / "control.json"
    json_write(control, {"Pause": False, "Stop": False, "CpuBackgroundProcessing": True, "CpuBackgroundCodecThreads": 1})
    run(["pwsh", "-NoProfile", "-NonInteractive", "-File", script,
         "-WorkPath", folder / "work", "-ControlPath", control, "-SummaryPath", summary,
         "-CheckpointHistoryPath", folder / "history", "-ReserveGB", "0", "-MinSavingPercent", "0", "-Preset", "ultrafast",
         "-FfmpegPath", tools / "ffmpeg.exe", "-FfprobePath", probe, *arguments], code)
    if crashed:
        assert not summary.exists()
        return
    return json.loads(summary.read_bytes())

seed = root / "seed.mp4"
run([tools / "ffmpeg.exe", "-hide_banner", "-nostdin", "-loglevel", "error", "-filter_threads", "1",
     "-f", "lavfi", "-i", "testsrc2=size=160x120:rate=12", "-frames:v", "24", "-c:v", "libx264",
     "-threads:v", "1", "-qp", "0", seed])
original = seed.read_bytes()

def layout(name):
    folder = root / name
    for sub in ("source", "work/jobs", "output", "history"):
        (folder / sub).mkdir(parents=True)
    return folder

def selected(folder, paths, manifest):
    path = folder / "selected.json"
    value = [str(item) for item in paths]
    if manifest:
        stamps = [{"SourcePath": str(item), "Stamp": {"bytes": item.stat().st_size,
                  "written": item.stat().st_mtime_ns // 100 + 116444736000000000}} for item in paths]
        value = {"ManifestVersion": 1, "Paths": value, "ExpectedSources": stamps}
    json_write(path, value)
    return path

for mode, manifest in (("sequential", False), ("concurrent", True)):
    f = layout(mode)
    good = f / "source/good.mp4"
    unfinished = f / "source/unclosed.mp4.part"
    for path in (good, unfinished):
        path.write_bytes(original)
    old = f / "previous source/gone.mp4"
    target = f / "previous output/gone.mkv"
    prior = f / "work/jobs" / job_id(old, target, "Keep")
    prior.mkdir()
    (prior / "input.mp4").write_bytes(original)
    json_write(prior / "job.json", {"WorkflowVersion": 2, "Language": "en-GB", "Mode": "Keep", "State": "Published",
               "SourcePath": str(old), "OutputPath": str(target), "OriginalDeleted": False, "LocalOriginalOnly": False})
    report = invoke(f, ["-SourcePath", f / "source", "-OutputPath", f, "-OutputScope", "source-root",
                        "-SelectedPathFile", selected(f, [unfinished, good], manifest), "-CRF", "32", "-Container", "mkv",
                        "-ReplaceOriginal", "-MoveOriginals", "-ProcessingMode", mode, "-MaxConcurrentFiles", "2"])
    assert report["Status"] == "Complete" and report["Counts"]["Failed"] == 0 and len(report["RecoveryWarnings"]) == 1, report
    assert report["Counts"]["Encoded"] == 1 and (f / "source/good.mkv").is_file(), report
    assert [(row["Status"], row["QueueComplete"]) for row in report["Results"] if row["SourcePath"] == str(unfinished)] == [("Skipped", True)]
    assert unfinished.read_bytes() == original and not unfinished.with_suffix(".mkv").exists()
    assert (prior / "input.mp4").read_bytes() == original

# Some old saved selections use the selected file as the source root. A
# download that vanished before resume is still a single terminal safe skip.
f = layout("missing-partial")
partial = f / "source/missing.mp4.part"
report = invoke(f, ["-SourcePath", partial, "-SelectedPathFile", selected(f, [partial], False),
                    "-ReplaceOriginal", "-MoveOriginals"])
assert report["Counts"]["Skipped"] == 1 and report["Counts"]["Failed"] == 0 and len(report["Results"]) == 1, report
assert report["Results"][0]["SourcePath"] == str(partial) and report["Results"][0]["QueueComplete"] is True

# Inject the deterministic equivalent of a listed entry vanishing or losing
# permission immediately before GetAttributes, keeping the actual recursive
# walker, collision preflight, engine, and FFmpeg admission in use.
f = layout("direct-discovery")
(f / "source/nested").mkdir()
for name in ("denied.mp4", "sibling.mp4", "nested/child.mp4"):
    (f / "source" / name).write_bytes(original)
source = runner.read_text(encoding="utf-8-sig")
needle = "    try { return [IO.File]::GetAttributes($Path) }"
assert source.count(needle) == 1
injected = f / "synthetic-unavailable.ps1"
injected.write_text(source.replace(needle, """    try {
        if ([IO.Path]::GetFileName($Path) -eq 'denied.mp4') { throw [IO.IOException]::new('Synthetic unavailable directory entry') }
        return [IO.File]::GetAttributes($Path)
    }"""), encoding="utf-8-sig")
report = invoke(f, ["-SourcePath", f / "source", "-OutputPath", f / "output", "-Container", "mkv", "-CRF", "32"], script=injected)
assert report["Counts"]["Encoded"] == 2 and report["Counts"]["Failed"] == 0, report
assert (f / "output/sibling.mkv").is_file() and (f / "output/nested/child.mkv").is_file()
assert not (f / "output/denied.mkv").exists() and (f / "source/denied.mp4").read_bytes() == original

for mode in ("sequential", "concurrent"):
    f = layout(f"selected-container-collision-{mode}")
    first, second, good = (f / "source/episode.mp4", f / "source/episode.mov", f / "source/good.mp4")
    for path in (first, second, good):
        path.write_bytes(original)
    report = invoke(f, ["-SourcePath", f / "source", "-SelectedPathFile", selected(f, [first, second, good], True),
                        "-Container", "mkv", "-CRF", "32", "-ReplaceOriginal", "-MoveOriginals",
                        "-ProcessingMode", mode, "-MaxConcurrentFiles", "2"])
    assert report["Counts"]["Encoded"] == 3 and report["Counts"]["Failed"] == 0, report
    assert not any(p.exists() for p in (first, second, first.with_suffix(".mkv"), good))
    outputs = [f / "source/episode (mp4).mkv", f / "source/episode (mov).mkv", good.with_suffix(".mkv")]
    assert all(path.is_file() for path in outputs)
    assert {Path(row["OutputPath"]) for row in report["Results"]} == set(outputs)
    again = invoke(f, ["-SourcePath", f / "source", "-Container", "mkv", "-CRF", "32",
                       "-ReplaceOriginal", "-MoveOriginals", "-ProcessingMode", mode])
    assert again["Counts"]["Encoded"] == 0 and again["Counts"]["Failed"] == 0, again

# The automatic name must never take another source's normal target.
f = layout("reserved-suffix")
sources = [f / "source" / leaf for leaf in ("clip.mp4", "Clip.mov", "clip (mp4).avi")]
for path in sources:
    path.write_bytes(original)
report = invoke(f, ["-SourcePath", f / "source", "-Container", "mkv", "-ReplaceOriginal",
                    "-SelectedPathFile", selected(f, sources[:2], True)], code=1)
assert report["Counts"]["Failed"] == 2 and all(path.read_bytes() == original for path in sources)
assert not list((f / "source").glob("*.mkv"))

# Two unselected siblings cannot block a single checked file. Full-folder
# discovery reports the two conflicting paths individually the next time.
f = layout("unselected-collision")
bad = [f / "source/same.mp4", f / "source/same.mkv"]
good = f / "source/unrelated.mp4"
for path in [*bad, good]:
    path.write_bytes(original)
flags = ["-SourcePath", f / "source", "-Container", "mkv", "-OutputPath", f / "output", "-OutputScope", "legacy", "-CRF", "32"]
report = invoke(f, [*flags, "-SelectedPathFile", selected(f, [good], True)])
assert report["Counts"]["Failed"] == 0 and [r["SourcePath"] for r in report["Results"]] == [str(good)], report
report = invoke(f, flags, code=1)
assert sorted(row["SourcePath"] for row in report["Results"] if row["Status"] == "Failed") == sorted(map(str,bad)), report
assert (f / "output/unrelated.mkv").is_file() and all(path.read_bytes() == original for path in bad)

# Full Test Sample needs one usable candidate. A different destination
# collision must not fail that sample or publish extra results to its queue.
for mode in ("sequential", "concurrent"):
    f = layout(f"full-sample-collision-{mode}")
    first, second = (f / "source/episode.mp4", f / "source/episode.mov")
    nested = f / "source/nested"
    nested.mkdir()
    good, next_good = nested / "good.mp4", nested / "other.mp4"
    for path in (first, second, good, next_good):
        path.write_bytes(original)
    flags = ["-SourcePath", f / "source", "-Container", "mkv", "-OutputPath", f / "output",
             "-OutputScope", "legacy", "-CRF", "32", "-ProcessingMode", mode, "-MaxConcurrentFiles", "2"]
    choice = [] if mode == "sequential" else ["-SelectedPathFile", selected(f, [first, second, good, next_good], True)]
    sample = invoke(f, [*flags, "-Limit", "1", *choice])
    assert sample["Status"] == "Complete" and sample["Counts"]["Failed"] == 0, sample
    assert sample["Counts"]["Examined"] == 1 and sample["Counts"]["Eligible"] == 1 and len(sample["Results"]) == 1, sample
    row = sample["Results"][0]
    assert row["Status"] == "Kept" and Path(row["SourcePath"]) in (good, next_good) and Path(row["OutputPath"]).is_file(), row
    assert len(list((f / "output").rglob("*.mkv"))) == 1 and all(path.read_bytes() == original for path in (first, second, good, next_good))
    held = invoke(f, [*flags, "-Limit", "1", "-SelectedPathFile", selected(f, [first, second], False)], code=1)
    assert held["Counts"]["Eligible"] == 0 and len(held["Results"]) == 1 and "No full sample" in held["Error"], held
    assert all(path.name in held["Error"] for path in (first, second)) and "Rename" in held["Error"], held
    # A capped library run still reports both conflicting sources.
    limited = invoke(f, [*flags, "-Limit", "2"], code=1)
    assert limited["Counts"]["Eligible"] == 2 and sorted(row["SourcePath"] for row in limited["Results"] if row["Status"] == "Failed") == sorted(map(str, (first, second))), limited

# Resume old published replacements after the worker exited before disposing
# of the original. Windows must reject a rename during FFprobe's read pin,
# and the deletion handle must detect a swap immediately after that pin closes.
for container, function, source_var in (("original", "Complete-Replacement", "backup"),
                                         ("mkv", "Complete-ContainerReplacement", "source")):
    for inject_swap in (False, True):
        f = layout(f"legacy-replacement-pin-{container}-{inject_swap}")
        item = f / "source/original.mp4"
        item.write_bytes(original)
        args = ["-SourcePath", f / "source", "-Container", container, "-ReplaceOriginal", "-CRF", "32"]
        entry = f"function {function}([hashtable] $Journal, [string] $JobDirectory, [string[]] $StageNames) {{\n"
        assert source.count(entry) == 1
        cut = f / "interrupt-before-removal.ps1"
        cut.write_text(source.replace(entry, entry + "    [Environment]::Exit(39)\n"), encoding="utf-8-sig")
        invoke(f, args, code=39, script=cut, crashed=True)
        journal_path, = (f / "work/jobs").glob("*/job.json")
        job = json.loads(journal_path.read_bytes())
        assert job.pop("ChapterVerificationVersion") == 1 and job["State"] in ("Replaced", "ContainerPublished")
        json_write(journal_path, job)
        before = Path(job["BackupPath"]) if container == "original" else item
        after = Path(job["OutputPath"])
        held = before.with_name(before.name + ".before-swap")
        assert before.read_bytes() == original and digest(after.read_bytes()) == job["OutputHash"]
        checked = f / "sharing-violation.txt"
        pin_check = "        Assert-GlobalMetadata (Read-Probe $Source $JobDirectory 'input-probe') (Read-Probe $Output $JobDirectory 'output-probe')"
        assert source.count(pin_check) == 1
        race = """
        $probeSwap = $Source + '.test-rename'
        try { [IO.File]::Move($Source, $probeSwap, $false) }
        catch [IO.IOException] {
            if (($_.Exception.GetBaseException().HResult -band 0xffff) -notin 32, 33) { throw }
            [IO.File]::WriteAllText('MARKER', 'pinned')
        }
        if ([IO.File]::Exists($probeSwap)) { [IO.File]::Move($probeSwap, $Source, $false); throw 'The probe source was not pinned.' }
""".replace("MARKER", str(checked).replace("'", "''"))
        instrumented = source.replace(pin_check, race + pin_check)
        if inject_swap:
            target = "$" + source_var
            hook = f"            Confirm-RecordedSourceMetadata {target} "
            assert instrumented.count(hook) == 1
            line = next(line for line in instrumented.splitlines() if line.startswith(hook))
            swap = f"""
            [IO.File]::Move({target}, ({target} + '.before-swap'), $false)
            $changed = [IO.File]::ReadAllBytes(({target} + '.before-swap'))
            $changed[0] = $changed[0] -bxor 1
            [IO.File]::WriteAllBytes({target}, $changed)
"""
            instrumented = instrumented.replace(line + "\n", line + "\n" + swap)
        check_script = f / "try-source-swap.ps1"
        check_script.write_text(instrumented, encoding="utf-8-sig")
        outcome = invoke(f, [*args, "-RestoreOnly"], code=1 if inject_swap else 0, script=check_script)
        job = json.loads(journal_path.read_bytes())
        assert checked.read_text() == "pinned" and digest(after.read_bytes()) == job["OutputHash"]
        if inject_swap:
            assert outcome["Counts"]["Failed"] == 1 and held.read_bytes() == original
            assert before.is_file() and before.stat().st_size == len(original) and before.read_bytes() != original
            assert (journal_path.parent / "input.mp4").read_bytes() == original
        else:
            assert job["ChapterVerificationVersion"] == 1 and job["OriginalDeleted"] and not before.exists()

# Identical effective worker arguments must share the same successful check.
f = layout("concurrent-capability-cache")
samples = [f / f"source/capability-{index}.mp4" for index in range(3)]
for path in samples:
    path.write_bytes(original)
calls = f / "capability-calls.txt"
needle = "        [void](Invoke-MediaTool $script:FfmpegExe $test $script:RunRoot $name)"
assert source.count(needle) == 1
instrumented = f / "count-capability-checks.ps1"
marker = str(calls).replace("'", "''")
instrumented.write_text(source.replace(needle, f"        [IO.File]::AppendAllText('{marker}', 'checked' + [Environment]::NewLine)\n{needle}"), encoding="utf-8-sig")
report = invoke(f, ["-SourcePath", f / "source", "-OutputPath", f / "output", "-Container", "mkv",
                    "-SelectedPathFile", selected(f, samples, True), "-CRF", "32",
                    "-ProcessingMode", "concurrent", "-MaxConcurrentFiles", "2"], script=instrumented)
assert report["Counts"]["Encoded"] == 3 and report["Counts"]["Failed"] == 0, report
assert calls.read_text(encoding="utf-8").splitlines() == ["checked"], calls.read_text(encoding="utf-8")

# Each concurrent worker still sees a verified, legacy-layout Keep publication
# when its parent requests another preset. It must refuse a duplicate encode.
f = layout("legacy-worker")
p = f / "source/legacy.mp4"
p.write_bytes(original)
args = ["-SourcePath", f / "source", "-OutputPath", f / "output", "-Container", "mkv"]
report = invoke(f, [*args, "-CRF", "32", "-SelectedPathFile", selected(f, [p], False)])
assert report["Counts"]["Encoded"] == 1
target = f / "output/legacy.mkv"
historic_hash = digest(target.read_bytes())
job = f / "work/jobs" / job_id(p, target, "Keep") / "job.json"
contents = job.read_bytes()
job.rename(f / "history" / (job.parent.name + "-" + digest(contents) + ".json"))
neighbour = f / "source/new.mp4"
neighbour.write_bytes(original)
report = invoke(f, [*args, "-OutputScope", "source-root", "-CRF", "34", "-SelectedPathFile", selected(f, [p, neighbour], False),
                    "-ProcessingMode", "concurrent", "-MaxConcurrentFiles", "2"], 1)
rows = {row["SourcePath"]: row for row in report["Results"]}
assert rows[str(p)]["Status"] == "Failed" and "different settings" in rows[str(p)]["Reason"]
assert rows[str(neighbour)]["Status"] == "Kept" and report["Counts"]["Encoded"] == 1
assert not (f / "output/source/legacy.mkv").exists() and digest(target.read_bytes()) == historic_hash

# A targeted recovery must use the selected transaction's immutable locations.
# Exercise two independent protected originals, an occupied destination, and a
# repeated request after successful restoration without running a new encode.
f = layout("selected-recovery")
baseline = root / "sequential"
base_path = next(path for path in (baseline / "work/jobs").glob("*/job.json")
                 if json.loads(path.read_bytes())["Mode"] == "Move")
template = json.loads(base_path.read_bytes())
ids = []
for name in ("one", "two", "three", "four"):
    p = f / "source" / (name + ".mp4")
    target = p.with_suffix(".mkv")
    ident = job_id(p, target, "Move")
    ids.append(ident)
    directory = f / "work/jobs" / ident
    directory.mkdir()
    (directory / "input.mp4").write_bytes(original)
    journal = dict(template, SourcePath=str(p), OutputPath=str(target), State="RestorePending",
        LocalOriginalOnly=True, OriginalDeleted=True, ReturnPending=True, RestorePath="", RestoreFinalState="", OutputHash="",
        OutputLength=0, TemporaryPath=str(target)+".codex-"+ident[:16]+".partial")
    if name == "one":
        del journal["ReturnPending"]  # Older restore journals used the state alone.
    if name in ("three", "four"):
        validated = (baseline / "source/good.mkv").read_bytes()
        (directory / "encoded.mkv").write_bytes(validated)
        # Publication is an explicit journal state. RestorePending with a hash
        # now restores the original (see deferred-returns.py legacy).
        journal.update(State="MovePublishing", OutputHash=digest(validated), OutputLength=len(validated))
        if name == "three":
            journal.pop("ChapterVerificationVersion")  # Old receipts still require live metadata verification.
    json_write(directory / "job.json", journal)
other_journal = f / "work/jobs" / ids[1] / "job.json"
before = other_journal.read_bytes()
selection = f / "returned-jobs.json"
flags = ["-RestoreOnly", "-SelectedRecoveryOnly", "-SelectedRecoveryFile", selection, "-ReplaceOriginal", "-MoveOriginals"]
json_write(selection, [ids[0]])
report = invoke(f, flags)
assert report["Counts"]["Encoded"] == 0 and [(r["JobId"], r["Status"]) for r in report["SelectedRecoveryResults"]] == [(ids[0], "Returned")], report
assert (f / "source/one.mp4").read_bytes() == original and other_journal.read_bytes() == before
assert not (f / "source/two.mp4").exists()
json_write(selection, [ids[0], "f"*64])
report = invoke(f, flags, 1)
assert {r["JobId"]: r["Status"] for r in report["SelectedRecoveryResults"]} == {ids[0]: "NoLongerPending", "f"*64: "NeedsReview"}, report
(f / "source/two.mp4").write_bytes(b"another file occupying the original location")
json_write(selection, [ids[1]])
report = invoke(f, flags, 1)
assert [r["Status"] for r in report["SelectedRecoveryResults"]] == ["StillPending"], report
assert (other_journal.parent / "input.mp4").read_bytes() == original
assert (f / "source/two.mp4").read_bytes() == b"another file occupying the original location"
json_write(selection, [ids[2]])
report = invoke(f, flags, 1, probe=f/"deliberately-absent-ffprobe.exe")
assert report["SelectedRecoveryResults"][0]["Status"] == "StillPending"
assert (f / "work/jobs" / ids[2] / "input.mp4").read_bytes() == original
report = invoke(f, flags)
entry, = report["SelectedRecoveryResults"]
assert entry["Status"] == "Returned" and "verified compressed file" in entry["Reason"], report
assert digest((f / "source/three.mkv").read_bytes()) == digest(validated) and not (f / "source/three.mp4").exists()
assert report["Counts"]["Encoded"] == 0 and (other_journal.parent / "input.mp4").read_bytes() == original
json_write(selection, [ids[3]])
report = invoke(f, flags, probe=f/"deliberately-absent-ffprobe.exe")
assert report["SelectedRecoveryResults"][0]["Status"] == "Returned" and (f / "source/four.mkv").read_bytes() == validated

# Terminate the real worker after it has flushed a verified prefix and saved
# its ownership. Disable delete-on-close only in the fault-injected copy to
# reproduce a share that left the source lease behind after disconnecting.
lease_flag = "0x04200002,IntPtr.Zero"
assert source.count(lease_flag) == 1
preserve_lease = source.replace(lease_flag, "0x00200002,IntPtr.Zero")
copy_boundary = "                    Save-Journal $Transfer.Journal $Transfer.Directory\n"
assert preserve_lease.count(copy_boundary) == 1


def crash_transfer(folder, kind):
    path = folder / "interrupted-copy.ps1"
    injection = f"""
                    if ($Transfer.Kind -eq '{kind}') {{
                        $cut = [byte[]]::new([int][Math]::Min(4096, [Math]::Floor($inputStream.Length / 2)))
                        [VideoLibraryDiskSpace]::ReadWholeChunk($inputStream, $cut, $cut.Length)
                        $outputStream.Write($cut, 0, $cut.Length)
                        $outputStream.Flush($true)
                        [Environment]::Exit(37)
                    }}
"""
    path.write_text(preserve_lease.replace(copy_boundary, copy_boundary + injection), encoding="utf-8")
    return path


def move_arguments(folder):
    return ["-SourcePath", folder / "source", "-OutputPath", folder / "output",
            "-Container", "mkv", "-CRF", "32", "-MoveOriginals", "-ReplaceOriginal"]


def target_recovery(folder, identity):
    selection = folder / "one-return.json"
    json_write(selection, [identity])
    return ["-RestoreOnly", "-SelectedRecoveryOnly", "-SelectedRecoveryFile", selection, "-MoveOriginals", "-ReplaceOriginal"]


f = layout("copy-interrupted")
p = f / "source/input.mp4"
p.write_bytes(original)
invoke(f, move_arguments(f), code=37, script=crash_transfer(f, "publication"), crashed=True)
target = p.with_suffix(".mkv")
ident = job_id(p, target, "Move")
job_path = f / "work/jobs" / ident / "job.json"
job = json.loads(job_path.read_bytes())
cut = Path(job["TemporaryPath"])
source_lock = Path(str(p) + ".codex-compress.lock")
lease_marker = source_lock.read_bytes()
encoded = (job_path.parent / "encoded.mkv").read_bytes()
prefix = cut.read_bytes()
assert job["State"] == "MovePublishing" and job["ReturnPending"]
assert job["PublicationTemporaryIdentity"] and 0 < len(prefix) < len(encoded) and prefix == encoded[:len(prefix)]
assert b"Media Foundry media lease 1" in lease_marker
assert not p.exists() and not target.exists()
flags = target_recovery(f, ident)
changed = bytes([prefix[0] ^ 1]) + prefix[1:]
cut.write_bytes(changed)
report = invoke(f, flags, code=1)
assert report["SelectedRecoveryResults"][0]["Status"] == "StillPending"
assert "different bytes" in report["SelectedRecoveryResults"][0]["Reason"]
assert cut.read_bytes() == changed and (job_path.parent / "input.mp4").read_bytes() == original
cut.write_bytes(prefix)

# Replacing the interrupted temporary with an identical prefix at the same
# pathname must also be refused. Put the actual owned file back to retry.
saved = cut.with_name("confirmed-original-fragment")
cut.rename(saved)
cut.write_bytes(prefix)
report = invoke(f, flags, code=1)
assert report["SelectedRecoveryResults"][0]["Status"] == "StillPending"
assert "different file identity" in report["SelectedRecoveryResults"][0]["Reason"]
assert cut.read_bytes() == prefix and not target.exists()
cut.unlink()
saved.rename(cut)
report = invoke(f, flags)
assert report["Counts"]["Encoded"] == 0 and target.read_bytes() == encoded
assert not cut.exists() and not source_lock.exists()
assert json.loads(job_path.read_bytes())["State"] == "Complete"

# A file can reach its final name just before the journal update is lost.
# Recovery must verify the existing file and finish the old transaction.
f = layout("rename-before-checkpoint")
p = f / "source/renamed.mp4"
p.write_bytes(original)
after_move = "    [IO.File]::Move($job.remoteTemporary, $job.output, $false)\n    $journal['State'] = 'MovePublished';"
assert preserve_lease.count(after_move) == 1
injected = f / "interrupted-rename.ps1"
injected.write_text(preserve_lease.replace(after_move,after_move.replace(
    "\n    $journal", "\n    [Environment]::Exit(37)\n    $journal")),encoding="utf-8")
invoke(f, move_arguments(f), code=37, script=injected, crashed=True)
target = p.with_suffix(".mkv")
ident = job_id(p, target, "Move")
job_path = f / "work/jobs" / ident / "job.json"
job = json.loads(job_path.read_bytes())
assert job["State"] == "MovePublishing" and target.is_file()
encoded = target.read_bytes()
report = invoke(f, target_recovery(f, ident))
assert report["Counts"]["Encoded"] == 0 and target.read_bytes() == encoded
assert report["SelectedRecoveryResults"][0]["Status"] == "Returned"
assert json.loads(job_path.read_bytes())["State"] == "Complete"

# A stop can restore the original while a publication temporary is pending.
# Once the original is verified at its final location, only the owned prefix
# becomes redundant.
f = layout("original-already-restored")
p = f / "source/restored-before-retry.mp4"
p.write_bytes(original)
invoke(f, move_arguments(f), code=37, script=crash_transfer(f, "publication"), crashed=True)
target = p.with_suffix(".mkv")
ident = job_id(p, target, "Move")
job_path = f / "work/jobs" / ident / "job.json"
job = json.loads(job_path.read_bytes())
cut = Path(job["TemporaryPath"])
assert cut.is_file() and not p.exists()
p.write_bytes(original)
report = invoke(f, target_recovery(f, ident))
assert p.read_bytes() == original and not cut.exists() and not target.exists()
assert report["Counts"]["Encoded"] == 0 and json.loads(job_path.read_bytes())["State"] == "Restored"

# Restore the original when there is no validated encode to publish.
f = layout("restore-interrupted")
p = f / "source/restore.mp4"
target = p.with_suffix(".mkv")
ident = job_id(p, target, "Move")
job_path = f / "work/jobs" / ident / "job.json"
job_path.parent.mkdir()
(job_path.parent / "input.mp4").write_bytes(original)
json_write(job_path, dict(template, SourcePath=str(p), OutputPath=str(target), State="RestorePending",
    LocalOriginalOnly=True, OriginalDeleted=True, ReturnPending=True, RestorePath="", OutputHash="", OutputLength=0,
    TemporaryPath=str(target)+".codex-"+ident[:16]+".partial"))
flags = target_recovery(f, ident)
invoke(f, flags, code=37, script=crash_transfer(f, "restoration"), crashed=True)
job = json.loads(job_path.read_bytes())
cut = Path(job["RestorePath"])
assert job["RestorationTemporaryIdentity"] and cut.read_bytes() == original[:cut.stat().st_size]
report = invoke(f, flags)
assert p.read_bytes() == original and not target.exists() and not cut.exists()
assert "original was restored" in report["SelectedRecoveryResults"][0]["Reason"]
assert report["Counts"]["Encoded"] == 0

# Leave a genuine lease only after a completed job. A normal run can release
# it using the terminal journal without re-encoding its verified output.
f = layout("complete-lease")
p = f / "source/complete.mp4"
p.write_bytes(original)
injected = f / "retained-lock.ps1"
injected.write_text(preserve_lease, encoding="utf-8")
report = invoke(f, move_arguments(f), script=injected)
source_lock = Path(str(p) + ".codex-compress.lock")
assert source_lock.is_file()
target = p.with_suffix(".mkv")
encoded = target.read_bytes()
report = invoke(f, move_arguments(f))
assert report["Counts"]["Encoded"] == 0 and target.read_bytes() == encoded and not source_lock.exists()

# Two distinct collisions must leave their files alone and let a healthy
# sibling finish, including a lock deliberately held by another process.
f = layout("lease-collisions")
unknown = f / "source/unowned.mp4"
active = f / "source/active.mp4"
sibling = f / "source/sibling.mp4"
for p in (unknown, active, sibling):
    p.write_bytes(original)
old_lock = Path(str(unknown) + ".codex-compress.lock")
old_lock.write_bytes(b"unrecognised lock data")
held_lock = Path(str(active) + ".codex-compress.lock")
held_lock.write_bytes(b"active owner")
kernel.CreateFileW.argtypes = [ctypes.c_wchar_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_void_p,
                              ctypes.c_ulong, ctypes.c_ulong, ctypes.c_void_p]
kernel.CreateFileW.restype = ctypes.c_void_p
kernel.CloseHandle.argtypes = [ctypes.c_void_p]
held = kernel.CreateFileW(str(held_lock), 0x80000000, 0, None, 3, 0x80, None)
assert held not in (None, ctypes.c_void_p(-1).value)
try:
    report = invoke(f, move_arguments(f), code=1)
finally:
    kernel.CloseHandle(held)
assert report["Counts"]["Failed"] == 2 and report["Counts"]["Encoded"] == 1
assert old_lock.read_bytes() == b"unrecognised lock data" and held_lock.read_bytes() == b"active owner"
assert unknown.read_bytes() == original and active.read_bytes() == original and sibling.with_suffix(".mkv").is_file()

def media_info(path):
    result = subprocess.run([str(tools / "ffprobe.exe"), "-v", "error", "-show_streams", "-show_chapters",
                             "-of", "json", str(path)], env=env, capture_output=True, check=True, timeout=20,
                            creationflags=subprocess.CREATE_NO_WINDOW | subprocess.IDLE_PRIORITY_CLASS)
    return json.loads(result.stdout)


def timecode_fixture(path, *, chapters=None, subtitles=None):
    args = [tools / "ffmpeg.exe", "-hide_banner", "-nostdin", "-v", "error", "-n",
            "-i", seed, "-f", "lavfi", "-i", "sine=duration=2"]
    if chapters is not None:
        args += ["-f", "ffmetadata", "-i", chapters]
    if subtitles is not None:
        args += ["-i", subtitles, "-map", "3:s", "-c:s", "mov_text", "-disposition:s:0", "forced"]
    args += ["-map", "0:v", "-map", "1:a", "-c:v", "copy", "-c:a", "aac", "-metadata:s:a:0", "language=eng"]
    if chapters is not None:
        args += ["-map_chapters", "2"]
    args += ["-timecode", "00:00:00:00", path]
    run(args)


# FFmpeg can recreate timecode data on MP4 output. Preserve the ordinary
# subtitle and chapter markers, including the muxer's structural chapter index.
f = layout("auxiliary-mp4")
chapters = f / "chapters.txt"
chapters.write_text(";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1500\ntitle=Generated chapter\n", encoding="utf-8")
captions = f / "captions.srt"
captions.write_text("1\n00:00:00,100 --> 00:00:00,900\nGenerated caption\n", encoding="utf-8")
mp4 = f / "source/timecode.mp4"
timecode_fixture(mp4, chapters=chapters, subtitles=captions)
before = media_info(mp4)
assert any(track["codec_type"] == "data" and track["codec_tag_string"] == "tmcd" for track in before["streams"])
original_with_data = mp4.read_bytes()
args = ["-SourcePath", f / "source", "-OutputPath", f / "output", "-CRF", "32", "-Container", "mp4"]
report = invoke(f, args)
rows = report["Results"]
assert report["Counts"]["Encoded"] == 0 and len(rows) == 1 and rows[0]["Status"] == "Skipped"
assert "(data, tmcd)" in rows[0]["Reason"] and "Omit Auxiliary Data Tracks" in rows[0]["Reason"]
assert not (f / "output/timecode.mp4").exists() and mp4.read_bytes() == original_with_data
report = invoke(f, [*args, "-OmitAuxiliaryDataTracks"])
assert report["Counts"]["Encoded"] == 1 and report["Counts"]["Failed"] == 0, report
target = f / "output/timecode.mp4"
after = media_info(target)
assert [(s["codec_type"], s["codec_tag_string"]) for s in after["streams"] if s["codec_type"] == "data"] == [("data", "text")]
assert {s["codec_type"] for s in after["streams"]} == {"video", "audio", "subtitle", "data"}
assert next(s for s in after["streams"] if s["codec_type"] == "subtitle")["disposition"]["forced"] == 1
assert next(s for s in after["streams"] if s["codec_type"] == "audio")["tags"]["language"] == "eng"
def chapter_signature(probe):
    return [(c["start_time"], c["end_time"], c["tags"]["title"]) for c in probe["chapters"]]
assert chapter_signature(before) == chapter_signature(after)
assert mp4.read_bytes() == original_with_data
journal = json.loads((f / "work/jobs" / job_id(mp4, target, "Keep") / "job.json").read_bytes())
assert journal["Settings"]["OmitAuxiliaryDataTracks"] is True

# Concurrent workers must use the setting for a selected timecode clip, while
# the optional mapping also works for a normal clip with no auxiliary track.
f = layout("auxiliary-concurrent")
source = f / "source/camera.mp4"
timecode_fixture(source)
normal = f / "source/regular.mp4"
normal.write_bytes(original)
camera_before = source.read_bytes()
args = ["-SourcePath", f / "source", "-OutputPath", f / "output", "-CRF", "32", "-Container", "mkv",
        "-OmitAuxiliaryDataTracks", "-ProcessingMode", "concurrent", "-MaxConcurrentFiles", "2"]
report = invoke(f, args)
assert report["Counts"]["Encoded"] == 2 and report["Counts"]["Failed"] == 0, report
assert [s["codec_type"] for s in media_info(f / "output/camera.mkv")["streams"]] == ["video", "audio"]
assert [s["codec_type"] for s in media_info(f / "output/regular.mkv")["streams"]] == ["video"]
assert source.read_bytes() == camera_before and normal.read_bytes() == original

# Model an unrecognised stream with a synthetic probe after real discovery.
# The data-only option must not grant permission to drop an unrecognised type.
f = layout("auxiliary-unknown")
p = f / "source/unknown.mp4"
p.write_bytes(camera_before)
probe_line = "        $probe = Read-Probe $Path $jobDirectory 'input-probe'\n"
engine = runner.read_text(encoding="utf-8-sig")
assert engine.count(probe_line) == 1
script = f / "synthetic-unrecognised-track.ps1"
script.write_text(engine.replace(probe_line, probe_line + """        foreach ($stream in $probe['streams']) {
            if ($stream['codec_type'] -eq 'data') { $stream['codec_type'] = 'unknown'; [void]$stream.Remove('codec_name'); [void]$stream.Remove('codec_tag_string') }
        }
"""), encoding="utf-8")
report = invoke(f, ["-SourcePath", f / "source", "-OutputPath", f / "output", "-Container", "mkv",
                    "-OmitAuxiliaryDataTracks"], script=script)
assert report["Counts"]["Encoded"] == 0 and len(report["Results"]) == 1
assert report["Results"][0]["Status"] == "Skipped" and "Unrecognised tracks require individual review" in report["Results"][0]["Reason"]
assert p.read_bytes() == camera_before and not (f / "output/unknown.mkv").exists()

print(json.dumps({"Language": "en-GB", "Passed": True, "SequentialAndConcurrentProtectedPartialDownloads": True,
      "UnrelatedRecoveryPreserved": True, "HiddenOutputIgnored": True, "ConcurrentLegacyHistoryProtected": True,
      "UnavailableDirectEntryIsolated": True, "MissingSingleSelectionSkipped": True,
      "TargetedRecoveryOutcomes": True, "VerifiedCompressedReturn": True, "CrashResumePublication": True,
      "CrashResumeRestoration": True, "PublishedBeforeCheckpointRecovered": True, "RedundantOwnedPrefixRetired": True,
      "CompletedLeaseReleased": True, "UnrecognisedAndActiveArtifactsPreserved": True,
      "AuxiliaryDataOptInAndChapterPreservation": True, "AuxiliaryDataConcurrent": True,
      "UnrecognisedTracksStillRequireReview": True, "SyntheticEvidence": str(root)}))
