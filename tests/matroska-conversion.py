# Language: en-GB
"""Verify Matroska conversion and colour preservation on generated media."""
from datetime import datetime
from pathlib import Path
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile


runner = Path(__file__).resolve().parents[1] / "assets/Compress-VideoLibrary.ps1"
tools = Path(r"C:\ProgramData\chocolatey\lib\ffmpeg\tools\ffmpeg\bin")
root = Path(tempfile.mkdtemp(prefix="encby-matroska-", dir=sys.argv[1] if len(sys.argv) > 1 else None)).resolve()
env = dict(os.environ, APPDATA=str(root / "roaming"), LOCALAPPDATA=str(root / "local"))
for name in ("roaming", "local"):
    (root / name).mkdir()


def run(*command, expected=0):
    result = subprocess.run(
        [str(arg) for arg in command], env=env, capture_output=True, timeout=110,
        creationflags=subprocess.CREATE_NO_WINDOW | subprocess.BELOW_NORMAL_PRIORITY_CLASS,
    )
    if result.returncode != expected:
        raise AssertionError((result.returncode, result.stdout[-2600:], result.stderr[-1800:]))
    return result.stdout


def generate(path, dimensions, codec, encoding):
    run(
        tools / "ffmpeg.exe", "-hide_banner", "-nostdin", "-v", "error", "-n", "-filter_threads", "1",
        "-f", "lavfi", "-i", f"testsrc2=size={dimensions}:rate=24",
        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
        "-f", "lavfi", "-i", "sine=frequency=555:sample_rate=48000",
        "-map", "0:v:0", "-map", "1:a:0", "-map", "2:a:0",
        "-t", "1.5", "-c:v", codec, *encoding, "-c:a", "aac", "-b:a", "96k",
        "-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=deu",
        "-disposition:a:0", "default", "-disposition:a:1", "0", "-movflags", "+write_colr", path,
    )


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def probe(path, *args):
    return json.loads(run(tools / "ffprobe.exe", "-v", "error", *args, "-of", "json", path))


def packet_hashes(path):
    data = probe(path, "-show_packets", "-show_data_hash", "sha256", "-show_entries", "packet=stream_index,data_hash")
    return [(packet["stream_index"], packet["data_hash"]) for packet in data["packets"]]


def run_case(name, inputs, *options, minimum=2, target="mkv", failures=0, resume=False):
    case = root / name
    source = case / "library"
    source.mkdir(parents=True, exist_ok=resume)
    for item in inputs:
        shutil.copyfile(item, source / item.name)
    control = case / "control.json"
    control.write_text(json.dumps({"Pause": False, "Stop": False, "CpuBackgroundProcessing": True,
                                   "CpuBackgroundCodecThreads": 2}), encoding="utf-8")
    summary = case / ("resumed-summary-en-GB.json" if resume else "summary-en-GB.json")
    run(
        "pwsh", "-NoProfile", "-NonInteractive", "-File", runner, "-SourcePath", source,
        "-OutputPath", case / "output", "-OutputScope", "legacy", "-WorkPath", case / "work",
        "-ControlPath", control, "-SummaryPath", summary, "-ReserveGB", "0", "-MinSavingPercent", minimum,
        "-Container", target, "-Preset", "veryfast", "-CRF", "30",
        "-FfmpegPath", tools / "ffmpeg.exe", "-FfprobePath", tools / "ffprobe.exe", *options, expected=1 if failures else 0,
    )
    report = json.loads(summary.read_bytes())
    assert report["Counts"]["Failed"] == failures, report
    if not failures:
        assert report["Status"] == "Complete", report
    return source, report


# Stream-copy trimming writes an edit list with more than half a second
# of AAC preroll. Matroska counts it in duration but playback does not.
padded_source = root / "padded-source.mp4"
padded = root / "padded.mp4"
run(tools / "ffmpeg.exe", "-v", "error", "-nostdin", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30",
    "-f", "lavfi", "-i", "sine=f=421:r=44100", "-t", "6", "-c:v", "libx264", "-threads:v", "2",
    "-preset", "ultrafast", "-qp", "0", "-c:a", "aac", padded_source)
run(tools / "ffmpeg.exe", "-v", "error", "-ss", "0.710", "-i", padded_source, "-map", "0", "-c", "copy", padded)
library, report = run_case("aac-preroll", [padded], "-MaxFrameRate", "30000/1001")
product = Path(report["Results"][0]["OutputPath"])
assert report["Results"][0]["Status"] == "Kept" and digest(library / padded.name) == digest(padded)
def seconds(path):
    return float(probe(path, "-show_format")["format"]["duration"])
def audio_hash(path):
    return run(tools / "ffmpeg.exe", "-v", "error", "-xerror", "-i", path,
               "-map", "0:a:0", "-c:a", "pcm_s32le", "-f", "hash", "-")
assert seconds(product) - seconds(padded) > 0.5 and audio_hash(padded) == audio_hash(product)
# Simulate an output with different audio or a truncated picture. Neither
# can qualify for the padding exception even if the container looks plausible.
production = runner
engine_text = runner.read_text(encoding="utf-8-sig")
check = "                # Use the settings recorded against this exact staged encoding."
assert engine_text.count(check) == 1
for label, fault in [
    ("audio", "$digest = if ($media -eq $OutputFile) { 'SHA256=' + ('0' * 64) } else { $digest }"),
    ("picture", "$encodedProbe['streams'][0]['tags']['DURATION'] = '00:00:02.000000000'"),
]:
    runner = root / f"reject-{label}.ps1"
    if label == "audio":
        line = "        if ($digest -notmatch '^SHA256="
        assert engine_text.count(line) == 1
        mutated = engine_text.replace(line, "        " + fault + "\n" + line)
    else:
        mutated = engine_text.replace(check, "                " + fault + "\n" + check)
    runner.write_text(mutated, encoding="utf-8")
    library, rejected = run_case(f"reject-{label}", [padded], "-MaxFrameRate", "30000/1001",
                                 "-ReplaceOriginal", "-MoveOriginals", failures=1)
    assert "Timing could not be verified" in rejected["Results"][0]["Reason"], rejected
    assert digest(library / padded.name) == digest(padded) and not (library / "padded.mkv").exists()
runner = production


efficient = root / "efficient.mp4"
generate(efficient, "320x180", "libx265", ("-preset", "ultrafast", "-crf", "24", "-x265-params", "pools=2:frame-threads=1"))
av1 = root / "efficient-av1.mp4"
generate(av1, "320x180", "libaom-av1", ("-cpu-used", "8", "-row-mt", "1", "-threads:v", "2", "-crf", "36", "-b:v", "0"))

library, copied = run_case("keep", [efficient, av1], "-MaxHeight", "720", "-MaxFrameRate", "30000/1001", minimum=90)
assert copied["Counts"]["Encoded"] == 0 and copied["Counts"]["Remuxed"] == 2, copied
for original, codec in ((efficient, "hevc"), (av1, "av1")):
    row = next(row for row in copied["Results"] if Path(row["SourcePath"]).name == original.name)
    output = Path(row["OutputPath"])
    assert row["Status"] == "Kept" and row["QueueComplete"] and row["ContainerCopy"], row
    assert not row["ProcessingSampleEligible"], row
    assert output.suffix == ".mkv" and digest(output) == row["OutputHash"].lower()
    video = probe(output, "-select_streams", "v:0", "-show_streams")["streams"][0]
    assert video["codec_name"] == codec
    assert digest(library / original.name) == digest(original)
    assert sorted(packet_hashes(output)) == sorted(packet_hashes(original)), "A copied track changed its packet payloads."

tall = root / "needs-resize.mp4"
library, sample = run_case("full-av1-sample", [av1], "-Limit", "1", minimum=90)
sample_row = sample["Results"][0]
sample_file = Path(sample_row["OutputPath"])
assert sample["Counts"]["Remuxed"] == 1 and sample_row["ContainerCopy"], sample
assert sorted(packet_hashes(sample_file)) == sorted(packet_hashes(av1))
library, promoted = run_case("full-av1-sample", [], "-ReplaceOriginal", "-MoveOriginals", minimum=90, resume=True)
row = promoted["Results"][0]
assert row["ContainerCopy"] and row["Status"] == "Replaced", promoted
assert row["OutputHash"] == sample_row["OutputHash"], "The approved copy was regenerated instead of promoted."
assert not (library / av1.name).exists() and sorted(packet_hashes(Path(row["OutputPath"]))) == sorted(packet_hashes(av1))
generate(tall, "1280x800", "libx265", ("-preset", "ultrafast", "-crf", "10", "-x265-params", "pools=2:frame-threads=1"))
colour = root / "tagged-mpeg4.mp4"
generate(colour, "1920x1080", "mpeg4", ("-q:v", "2", "-colorspace:v:0", "bt709", "-color_primaries:v:0",
                                     "bt709", "-color_trc:v:0", "bt709", "-color_range:v:0", "pc"))
library, replaced = run_case(
    "replace", [efficient, tall, colour], "-MaxHeight", "720", "-MaxFrameRate", "30000/1001",
    "-ReplaceOriginal", "-MoveOriginals", "-ProcessingMode", "concurrent", "-MaxConcurrentFiles", "2",
)
assert replaced["Counts"]["Encoded"] == 2 and replaced["Counts"]["Remuxed"] == 1, replaced
for original in (efficient, tall, colour):
    row = next(row for row in replaced["Results"] if Path(row["SourcePath"]).name == original.name)
    final = library / original.with_suffix(".mkv").name
    assert row["Status"] == "Replaced" and row["QueueComplete"] and row["ContainerCopy"] == (original == efficient), row
    assert digest(final) == row["OutputHash"].lower() and not (library / original.name).exists()
    video = probe(final, "-select_streams", "v:0", "-show_streams")["streams"][0]
    assert video["codec_name"] == "hevc" and video["height"] == (180 if original == efficient else 720), video
    if original == colour:
        source_video = probe(colour, "-select_streams", "v:0", "-show_streams")["streams"][0]
        assert source_video["color_space"] == "bt709" and source_video["color_range"] == "pc"
        for field in ("color_range", "color_space", "color_transfer", "color_primaries"):
            if field in source_video:
                assert video[field] == source_video[field], (field, source_video, video)


# FFmpeg's generated MPEG-4 Visual headers omit signal information. Give
# the synthetic bitstream full range, no primaries, and the specified
# transfer and matrix codes. The MP4 container declares BT.709 separately.
unmarked = root / "unmarked.m4v"
run(tools / "ffmpeg.exe", "-v", "error", "-n", "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=24",
    "-t", "1.5", "-c:v", "mpeg4", "-threads:v", "1", "-q:v", "2", "-f", "m4v", unmarked)
visual_header = bytes.fromhex("00 00 01 b5 89 13")
raw = unmarked.read_bytes()
assert visual_header in raw
fields = "color_range,color_space,color_transfer,color_primaries"
for name, transfer_code, frame_transfer in (("equivalent", 6, "smpte170m"), ("different", 8, "linear")):
    # Same MPEG-4 Visual object identifier, then video signal/colour flags.
    # The last six bits align the next start code.
    tagged = root / f"{name}.m4v"
    bits = "100010010001110111" + f"{2:08b}{transfer_code:08b}{6:08b}" + "011111"
    new_header = bytes.fromhex("00 00 01 b5") + int(bits, 2).to_bytes(len(bits) // 8, "big")
    tagged.write_bytes(raw.replace(visual_header, new_header))
    clip = root / f"{name}.mp4"
    run(tools / "ffmpeg.exe", "-v", "error", "-n", "-i", tagged,
        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
        "-map", "0:v:0", "-map", "1:a:0", "-t", "1.5", "-c:v", "copy", "-c:a", "aac",
        "-metadata:s:a:0", "language=eng", "-color_range", "pc", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709",
        "-movflags", "+write_colr", clip)
    tagged_probe = probe(clip, "-select_streams", "v:0", "-read_intervals", "%+#12", "-show_frames",
                         "-show_entries", f"stream={fields}:frame={fields}")
    assert tagged_probe["streams"][0] == {"color_range": "pc", "color_space": "bt709", "color_transfer": "bt709",
                                         "color_primaries": "bt709"}, tagged_probe["streams"]
    assert tagged_probe["frames"] and all(frame["color_transfer"] == frame_transfer for frame in tagged_probe["frames"])

unmarked_colour = root / "unmarked-colour.mp4"
generate(unmarked_colour, "320x180", "libx264", ("-qp", "0", "-threads:v", "1",
                                                "-colorspace", "bt709", "-color_range", "tv"))
reserved = root / "reserved-colour.mp4"
run(tools / "ffmpeg.exe", "-v", "error", "-n", "-i", unmarked_colour, "-map", "0", "-c", "copy",
    "-bsf:v", "h264_metadata=colour_primaries=3:transfer_characteristics=3", "-color_range", "tv",
    "-colorspace", "bt709", "-color_primaries", "3", "-color_trc", "3", "-movflags", "+write_colr", reserved)
before = probe(reserved, "-select_streams", "v:0", "-show_entries", "stream=" + fields)["streams"][0]
assert before == {"color_range": "tv", "color_space": "bt709", "color_transfer": "reserved",
                  "color_primaries": "reserved"}

equivalent, different = (root / f"{name}.mp4" for name in ("equivalent", "different"))
library, report = run_case("colour-tags", [equivalent, different, reserved], "-MaxHeight", "720",
                           "-ReplaceOriginal", "-MoveOriginals", minimum=0, failures=1)
rows = {Path(row["SourcePath"]).stem: row for row in report["Results"]}
assert rows["equivalent"]["Status"] == "Replaced" and rows["equivalent"]["QueueComplete"], rows["equivalent"]
assert not (library / equivalent.name).exists()
verified = Path(rows["equivalent"]["OutputPath"])
assert digest(verified) == rows["equivalent"]["OutputHash"].lower()
result = probe(verified, "-select_streams", "v:0", "-read_intervals", "%+#12", "-show_frames",
               "-show_entries", f"stream=codec_name,height,{fields}:frame={fields}")
assert result["streams"][0]["codec_name"] == "hevc" and result["streams"][0]["height"] == 720, result["streams"]
expected_tags = tagged_probe["streams"][0]
assert {field: result["streams"][0][field] for field in fields.split(",")} == expected_tags
assert result["frames"] and all({field: frame[field] for field in fields.split(",")} == expected_tags
                                for frame in result["frames"])
assert [packet for index, packet in packet_hashes(verified) if index == 1] == [
    packet for index, packet in packet_hashes(equivalent) if index == 1
]
assert rows["different"]["Status"] == "Failed" and "colour transfer changed from bt709 to linear" in rows["different"]["Reason"], rows["different"]
assert digest(library / different.name) == digest(different) and not (library / different.with_suffix(".mkv").name).exists()
assert not list((root / "colour-tags" / "work").rglob("colour-repair.mkv"))
reserved_result = rows[reserved.stem]
assert reserved_result["Status"] == "Replaced" and reserved_result["QueueComplete"]
reserved_video = probe(Path(reserved_result["OutputPath"]), "-select_streams", "v:0",
                       "-show_entries", "stream=" + fields)["streams"][0]
assert reserved_video["color_range"] == "tv" and reserved_video["color_space"] == "bt709"


# Matroska can represent almost-square pixels as square when the displayed
# width rounds to the coded width. ASF tag names can also gain underscores.
ratio = root / "almost-square.mp4"
generate(ratio, "924x520", "libx264", ("-vf", "setsar=2080/2079:max=65535", "-qp", "0",
                                     "-preset", "ultrafast", "-threads:v", "1"))
wmv = root / "vbr-fields.wmv"
collision = root / "conflicting-fields.wmv"
for clip in (wmv, collision):
    tags = ("-metadata", "Buffer_Average=9999") if clip == collision else ()
    run(tools / "ffmpeg.exe", "-v", "error", "-n", "-filter_threads", "1", "-f", "lavfi",
        "-i", "testsrc2=size=320x180:rate=12", "-frames:v", "18", "-c:v", "wmv2", "-threads:v", "1",
        "-q:v", "1", "-metadata", "Buffer Average=5120", "-metadata", "VBR Peak=128000",
        "-metadata", "title=Generated title", "-metadata", "comment=Generated comment", *tags, clip)
ratio_stream = probe(ratio, "-select_streams", "v:0", "-show_streams")["streams"][0]
assert ratio_stream["sample_aspect_ratio"] == "2080:2079" and ratio_stream["display_aspect_ratio"] == "16:9"

library, report = run_case("matroska-representations", [ratio, wmv, collision], "-MaxHeight", "720",
                           "-ReplaceOriginal", "-MoveOriginals", minimum=0, failures=1)
rows = {Path(row["SourcePath"]).name: row for row in report["Results"]}
for clip in (ratio, wmv):
    assert rows[clip.name]["Status"] == "Replaced" and rows[clip.name]["QueueComplete"]
    assert not (library / clip.name).exists()
ratio_output = Path(rows[ratio.name]["OutputPath"])
video = probe(ratio_output, "-select_streams", "v:0", "-show_streams")["streams"][0]
sar = video["sample_aspect_ratio"]
assert video["width"] == 924 and video["height"] == 520 and sar in {"1:1", "2080:2079"}, video
wmv_output = Path(rows[wmv.name]["OutputPath"])
wmv_tags = {key.lower(): value for key, value in probe(wmv_output, "-show_format")["format"]["tags"].items()}
assert all(wmv_tags[name] == value for name, value in (("buffer_average", "5120"), ("vbr_peak", "128000"),
                                                       ("title", "Generated title"), ("comment", "Generated comment")))
assert rows[collision.name]["Status"] == "Failed" and "global metadata" in rows[collision.name]["Reason"]
assert digest(library / collision.name) == digest(collision)
assert not (library / collision.with_suffix(".mkv").name).exists()

library, kept = run_case("original", [efficient], target="original")
assert kept["Counts"]["Remuxed"] == 0 and kept["Counts"]["Encoded"] == 0, kept
assert kept["Results"][0]["Status"] == "Skipped" and digest(library / efficient.name) == digest(efficient)
assert not list((root / "original/output").rglob("*.mp4"))

# MP4 native dates, per-cue subtitle conversion and changed chapter ends were
# missed by fixtures that compared only the track codec and chapter count.
dated = root / "dated.mp4"
generate(dated, "320x180", "libx264", ("-preset", "ultrafast", "-qp", "0", "-threads:v", "1",
                                        "-metadata", "creation_time=2019-12-05T15:35:42Z"))
_, report = run_case("dated-mp4", [dated], minimum=0, target="mp4")
dated_result = Path(report["Results"][0]["OutputPath"])
date = probe(dated_result, "-show_format")["format"]["tags"]["creation_time"]
assert date == "2019-12-05T15:35:42.000000Z", date
custom_date = root / "custom-date.mp4"
run(tools/"ffmpeg.exe", "-v", "error", "-n", "-i", dated, "-map", "0", "-c", "copy",
    "-metadata", "creation_time=2019-12-05T15:35:42Z", "-metadata", "recording_note=Test note", "-movflags", "+use_metadata_tags", custom_date)
_, custom = run_case("dated-with-custom-tags", [custom_date], minimum=0, target="mp4")
custom_tags = probe(Path(custom["Results"][0]["OutputPath"]), "-show_format")["format"]["tags"]
assert custom_tags["recording_note"] == "Test note"
assert {datetime.fromisoformat(t.replace("Z", "+00:00")) for t in custom_tags["creation_time"].split(";")} == {
    datetime.fromisoformat("2019-12-05T15:35:42+00:00")}

captioned = []
for variant, cue in (("plain", "First line\nSecond line"), ("styled", "<i>Italic</i>")):
    srt = root / f"{variant}.srt"
    srt.write_text(f"1\n00:00:00,100 --> 00:00:00,450\n{cue}\n\n2\n00:00:00,850 --> 00:00:01,250\nCafé\n", encoding="utf-8")
    clip = root / f"captions-{variant}.mp4"
    run(tools / "ffmpeg.exe", "-v", "error", "-n", "-i", efficient, "-i", srt, "-map", "0",
        "-map", "1:0", "-c", "copy", "-c:s", "mov_text", "-metadata:s:s:0", "language=eng", clip)
    captioned.append(clip)
library, report = run_case("checked-subtitles", captioned, "-ReplaceOriginal", "-MoveOriginals", minimum=0)
rows = {Path(row["SourcePath"]).stem:row for row in report["Results"]}
assert rows["captions-plain"]["Status"] == "Replaced", rows
plain_output = Path(rows["captions-plain"]["OutputPath"])
subtitle = probe(plain_output, "-select_streams", "s", "-show_streams")["streams"][0]
assert subtitle["codec_name"] == "subrip" and subtitle["tags"]["language"] == "eng"
roundtrip = run(tools / "ffmpeg.exe", "-v", "error", "-i", plain_output, "-map", "0:s:0", "-f", "srt", "-").decode("utf-8").replace("\r\n","\n")
assert "00:00:00,100 --> 00:00:00,450\nFirst line\nSecond line" in roundtrip and "00:00:00,850 --> 00:00:01,250\nCafé" in roundtrip, roundtrip
assert rows["captions-styled"]["Status"] == "Skipped" and "Review Tracks" in rows["captions-styled"]["Reason"], rows
assert digest(library / captioned[1].name) == digest(captioned[1])

chaptered = []
for name, extra in (("notes", "comment=First note\n"), ("gap", "")):
    description = root / f"{name}.txt"
    description.write_text(";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=400\ntitle=Intro\n"
                           + extra + "[CHAPTER]\nTIMEBASE=1/1000\nSTART=950\nEND=1400\ntitle=Second\n", encoding="utf-8")
    clip = root / f"chapters-{name}.mkv"
    run(tools/"ffmpeg.exe", "-v", "error", "-n", "-i", dated, "-f", "ffmetadata", "-i", description,
        "-map", "0:v:0", "-map_chapters", "1", "-c", "copy", clip)
    chaptered.append(clip)
library, report = run_case("chapter-safe-replacement", chaptered, "-ReplaceOriginal", "-MoveOriginals", "-OmitAuxiliaryDataTracks", minimum=0, target="mp4", failures=1)
for clip in chaptered:
    row = next(row for row in report["Results"] if Path(row["SourcePath"]).name == clip.name and row["Status"] in {"Skipped", "Failed"})
    assert "chapter" in row["Reason"].lower(), row
    assert digest(library / clip.name) == digest(clip) and not (library / clip.with_suffix(".mp4").name).exists()
_, chapter_copy = run_case("chapter-preserving-copy", [chaptered[0]], minimum=0)
def timeline(path):
    return [(c["start_time"], c["end_time"], c["tags"]) for c in probe(path, "-show_chapters")["chapters"]]
assert timeline(Path(chapter_copy["Results"][0]["OutputPath"])) == timeline(chaptered[0])

# The two generated audio tracks have the same frame layout. Change a
# reserved two-bit field in one AC-3 frame without changing its container.
ac3_source = root / "clean-ac3.mp4"
run(tools / "ffmpeg.exe", "-nostdin", "-v", "error", "-n", "-f", "lavfi", "-i",
    "testsrc2=size=352x192:rate=12", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
    "-map", "0:v", "-map", "1:a", "-map", "1:a", "-c:v", "libx264", "-threads:v", "1",
    "-qp", "0", "-c:a", "ac3", "-b:a", "192k", "-metadata:s:a:0", "language=eng",
    "-metadata:s:a:1", "language=fra", "-disposition:a:0", "default", "-disposition:a:1", "0",
    "-t", "3", ac3_source)


def damage_ac3(data, track, packet):
    packets = probe(ac3_source, "-select_streams", f"a:{track}", "-show_packets", "-show_entries", "packet=pos")
    start = int(packets["packets"][packet]["pos"])
    assert data[start:start+2] == b"\x0b\x77"
    data[start+12] |= 0x30


damaged = bytearray(ac3_source.read_bytes())
damage_ac3(damaged, 0, 25)
damaged_ac3 = root / "damaged-ac3.mp4"
damaged_ac3.write_bytes(damaged)
strict = subprocess.run([str(tools / "ffmpeg.exe"), "-nostdin", "-v", "error", "-xerror",
                         "-err_detect", "explode", "-i", str(damaged_ac3),
                         "-map", "0:a:0", "-f", "null", "-"], env=env, capture_output=True,
                        timeout=30, creationflags=subprocess.CREATE_NO_WINDOW)
assert strict.returncode and b"delta bit allocation strategy reserved" in strict.stderr
damage_ac3(damaged, 1, 75)
damaged_both = root / "two-damaged-ac3-tracks.mp4"
damaged_both.write_bytes(damaged)
run("pwsh", "-NoProfile", "-File", Path(__file__).with_name("ac3-track-identification.ps1"),
    damaged_ac3, damaged_both, ac3_source, tools)

library, report = run_case("ac3-recovery", [damaged_ac3, damaged_both, ac3_source],
                           "-ReplaceOriginal", "-MoveOriginals", minimum=1, failures=1)
rows = {Path(row["SourcePath"]).name:row for row in report["Results"]}
repaired = rows[damaged_ac3.name]
assert repaired["Status"] == "Replaced" and repaired["QueueComplete"] and repaired["AudioRepairStream"] == 1, repaired
backup = Path(repaired["AudioRepairOriginalBackup"])
assert digest(backup) == digest(damaged_ac3)
repaired_copy = Path(repaired["OutputPath"])
run(tools / "ffmpeg.exe", "-nostdin", "-v", "error", "-xerror", "-err_detect", "explode",
    "-i", repaired_copy, "-map", "0:v", "-map", "0:a", "-f", "null", "-")
for track, healthy in ((1, False), (2, True)):
    before = [value for index, value in packet_hashes(damaged_ac3) if index == track]
    after = [value for index, value in packet_hashes(repaired_copy) if index == track]
    assert bool(before and after and before == after) == healthy
assert rows[ac3_source.name]["Status"] == "Replaced" and "AudioRepairStream" not in rows[ac3_source.name]
assert rows[damaged_both.name]["Status"] == "Failed" and digest(library / damaged_both.name) == digest(damaged_both)
assert not (library / damaged_both.with_suffix(".mkv").name).exists()
assert not list((root / "ac3-recovery" / "work").rglob("audio-repair-original.partial"))

library, report = run_case("ac3-separate-copy", [damaged_ac3], minimum=1, target="mp4")
repaired = report["Results"][0]
assert repaired["Status"] == "Kept" and repaired["AudioRepairStream"] == 1 and not repaired["AudioRepairOriginalBackup"]
assert digest(library / damaged_ac3.name) == digest(damaged_ac3)

# A previous Keep result may be live or archived. Promotion must preserve
# the repair information and a verified original in either case.
for move in (False, True):
    case_name = "promote-ac3-" + ("move" if move else "replace")
    library, kept = run_case(case_name, [damaged_ac3], minimum=1)
    assert kept["Results"][0]["AudioRepairStream"] == 1
    options = ["-ReplaceOriginal"]
    if move:
        history = root / case_name / "history"
        history.mkdir()
        journal, = (root / case_name / "work").rglob("job.json")
        journal.rename(history / (journal.parent.name + "-" + digest(journal) + ".json"))
        options += ["-MoveOriginals", "-CheckpointHistoryPath", history, "-ProcessingMode", "concurrent"]
    library, resumed = run_case(case_name, [], *options, minimum=1, resume=True)
    row = resumed["Results"][0]
    assert row["Status"] == "Replaced" and row["AudioRepairStream"] == 1, row
    assert digest(Path(row["AudioRepairOriginalBackup"])) == digest(damaged_ac3)
    assert resumed["Counts"]["Encoded"] == 0, resumed["Counts"]

for mode in ("sequential", "concurrent"):
    library, sample = run_case("damaged-sample-" + mode, [damaged_ac3],
                               "-ProcessingMode", mode, "-Limit", 1, minimum=1, failures=1)
    assert sample["Counts"]["Published"] == 0 and digest(library / damaged_ac3.name) == digest(damaged_ac3)

print(json.dumps({
    "Language": "en-GB", "Status": "Passed", "GeneratedMediaOnly": True,
    "VerifiedAacPreroll": True, "RejectedAlteredAudioAndShortVideo": True,
    "PreservedStreamPayloads": True, "CopyKeepsOriginal": True, "VerifiedMoveAndReplace": True,
    "PromotedExactAv1FullSample": True,
    "AppliedSelectedResolution": True, "PreservedTaggedColour": True, "KeepSourceContainerStillSkips": True,
    "PreservedEquivalentTransferAndSourcePrimaries": True, "DifferentTransferRetainedOriginal": True,
    "RepairedColourRetainedAudioPackets": True, "AcceptedReservedColourTags": True,
    "AcceptedMatroskaAspectRounding": True, "PreservedRenamedMetadataValues": True,
    "RefusedAmbiguousMetadata": True,
    "VerifiedPlainSubtitleCues": True, "StyledSubtitleRetained": True, "VerifiedRecordingTime": True,
    "ChangedChaptersCannotReplaceOriginal": True,
    "Ac3RepairPreservedOriginalBackup": True, "Ac3RepairPreservedOtherAudioPackets": True,
    "FailedAc3RecoveryRestoredOriginal": True, "Ac3RecoveryVerifiedSeparateMp4": True,
    "EvidenceFolder": str(root),
}))
