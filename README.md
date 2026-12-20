<p align="center">
  <img src="./icon.png" width="112" height="112" alt="EncBy pixel film reel">
</p>

<h1 align="center">EncBy</h1>

<p align="center">
  Compress a video library, compare the results and recover damaged files on Windows.
</p>

<p align="center">
  <a href="https://github.com/cantwalkwontrun/EncBy/releases/download/v0.20.54/EncBy-0.20.54-setup-x64.msi"><strong>Download Windows installer</strong></a> ·
  <a href="https://github.com/cantwalkwontrun/EncBy/releases/download/v0.20.54/EncBy-0.20.54-portable-x64.zip">Portable ZIP</a> ·
  <a href="https://github.com/cantwalkwontrun/EncBy/releases/tag/v0.20.54">Release notes</a> ·
  <a href="./LICENSE">MIT licence</a>
</p>

EncBy is a Windows x64 desktop app built in Rust. It uses FFmpeg and FFprobe to inspect, convert and check media locally. Try an encode on a short sample, compare the picture and estimated savings, then apply those settings to a queue. You can stop after the current video and pick up the remaining work later.

> [!IMPORTANT]
> **For your first batch, select Compression → Locations & File Handling → Copy To Separate Output.** Choose a separate destination and test a few files. The default, **Move & Return**, moves originals into job storage and can replace them after verification. Keep an independent backup and leave job storage intact until all originals have been accounted for.

[First run](#first-run) · [Compression](#compression) · [Analysis](#analysis) · [Integrity and repair](#integrity-and-repair) · [Media tools](#media-tools) · [Watch folders](#watch-folders) · [Saved batches](#saved-batches-and-recovery) · [Build](#build-from-source)

## First run

1. Install the **MSI** for your Windows account, or extract the **ZIP** to a writable folder and run `EncBy.exe`. The MSI adds a Start menu shortcut and an entry in Windows Installed apps. The ZIP needs no installation. Both use the same per-user settings.
2. Follow the welcome guide. In **App Settings → Install & Setup**, check for **PowerShell 7**, **FFmpeg** and **FFprobe**. Install missing tools before processing. Available encoders and quality measurements depend on your FFmpeg build and hardware.
3. Check the job storage location and free space. The default reserve is **100 GiB**. If the drive cannot maintain that reserve, choose another drive or adjust the reserve to fit your workload.
4. Drop files or folders into **Compression**, or use **Choose Videos** or **Choose Folders**. Select a file-handling mode, then use **Analysis** to test your choices before starting the batch.
5. Follow the active file and overall progress in the queue. Check the skipped list and review any held files when the run ends.

The Windows packages are unsigned. To check your download, compare the hash from PowerShell with the matching line in [SHA256SUMS.txt](https://github.com/cantwalkwontrun/EncBy/releases/download/v0.20.54/SHA256SUMS.txt).

```powershell
Get-FileHash .\EncBy-0.20.54-setup-x64.msi -Algorithm SHA256
```

## Compression

### Where the original goes

| File handling | During processing | After a successful check |
| --- | --- | --- |
| **Copy To Separate Output** | The source stays in place. | A separate copy goes to the selected destination. |
| **Copy & Replace** | EncBy works on a local copy. | The verified result replaces the original. |
| **Move & Return** | The original moves into job storage. It may be the only copy there. | The verified result returns to the source folder. If processing fails, EncBy attempts to restore the original. |

If a return fails, keep the job directory and reconnect the source drive or share. Review the recorded paths before moving anything manually. A successful decode check cannot establish that a video contains every scene you expected.

### Picture, sound and space

- **Codec and container.** Choose H.264/AVC, HEVC/H.265 or AV1. Keep the original container or select MP4 or MKV. A container change can sometimes copy compatible streams without encoding the picture again.
- **Encoder.** Choose CPU encoding or a supported NVIDIA NVENC, Intel Quick Sync or AMD hardware encoder. Set quality and speed, limit resolution or frame rate, crop the picture and configure audio handling. Save reusable encoding profiles for different devices.
- **Savings.** The initial minimum saving is 10% for a normal encode. EncBy can skip results that save too little and avoid re-encoding efficient HEVC or AV1 sources. Check the reason before retrying a skip.
- **Tracks.** Review alternate video streams, cover art, audio, subtitles and data. **Omit Auxiliary Data Tracks** is off by default. Enable it only if you accept losing the extra data, which can include timing or application-specific metadata. Keep a separate copy if unsure.
- **Workload.** Set CPU limits, background processing, concurrent file limits and storage limits. Use the activity view for the current stage, elapsed time and estimated finish. An estimate can change as the queue reaches larger or more complex files.

## Analysis

Use a representative scene with motion, fine detail or low light. Generate a sample and compare it with the original using the preview and playback controls. Review the estimated file size and saving, then change the quality or preset and try again. A sample is an estimate of the whole video.

**Compare Full Sample** opens the comparison view. **Measure Quality** can run SSIM and VMAF when the installed filters support them. Use those scores alongside a visual check, especially after cropping or resizing.

## Integrity and repair

**Full Integrity Scan** decodes picture and sound. Filter the results by **Ready to Review**, **Needs Action** or **Resolved**. The highlighted row controls the comparison panel. Checkboxes control bulk actions.

| Result | What to do |
| --- | --- |
| Decodes cleanly | No decode error was detected in the scanned material. Send it to compression if you want a smaller file. This does not prove a download is complete. |
| Container repair succeeded | EncBy rebuilt the container around readable streams. Open the recovered copy to check playback and seeking. |
| Salvage succeeded | A separate copy passed validation. Compare it with the original for missing scenes, sound gaps or sync problems. |
| Recovery failed | Read the technical details and keep the original. If bytes are missing, obtaining a complete source may be the only reliable fix. |

Use **Review Saved Recoveries** to return later. You can compress recovered copies or review a replacement explicitly. A recovered copy and a replacement are different stages. Check whether the original backup was retained before clearing job storage.

**Fill Short Video Gaps** uses local RIFE frame interpolation on compatible Vulkan hardware. It targets small, measurable gaps of up to three missing frames each, with at most eight gaps per copy. Generated frames approximate motion. They cannot recover the original picture or missing audio.

## Media tools

- **Tracks & Subtitles** lets you inspect tracks, choose what to keep, reorder audio and manage cover art. Check the output location and replacement choice before starting selected operations.
- **Subtitle Editor** supports text subtitles including SRT and ASS. Edit cues and timing, save drafts and export subtitles. Bitmap subtitles need OCR for text editing.
- **Find Subtitles** supports optional OpenSubtitles and custom providers. Configure and test the provider before searching. Provider credentials use Windows Credential Manager.
- **Extract Audio**, **Merge Videos** and **Trim Videos** add operations to the shared queue. Check stream compatibility before joining files.
- **Disc tools** use a separately installed MakeMKV console engine for supported drives, images and disc folders. Choose the engine in **App Settings → Install & Setup → Disc Engine**. Title import and physical-disc backup depend on that installation and its licence.

## Watch folders

Create a profile, choose a folder and apply compression settings. New profiles start in review mode. Enable automatic processing per profile when you are satisfied with the output. Built-in monitoring runs while EncBy is open, including in the notification area. Exiting stops monitoring.

You can also export a completion hook for a download client such as qBittorrent. Completed paths enter the chosen profile's queue. Test the hook with a separate output folder before enabling unattended processing.

## Saved batches and recovery

- **Stop After Current Video** lets the current item finish and records progress. Wait for the worker to finish before closing or disconnecting storage.
- On reopening, review saved settings and remaining work. Resume the saved batch to reuse completed results. EncBy checks saved results before continuing, so checking a file does not necessarily mean it is being encoded again.
- Review held items separately. Correct the cause and explicitly select the items to retry. Missing or inaccessible files can be held while other eligible work continues.
- After an interruption, check the queue, log and recovery details. Keep job storage available. Clearing a saved batch removes its place in the resume workflow.

### Storage and upgrades

| Location | Contents |
| --- | --- |
| `%LOCALAPPDATA%\Programs\EncBy` | Per-user MSI installation |
| `%LOCALAPPDATA%\EncBy` | Settings, saved batches, reports and other per-user application data |
| `Job Storage` beside the executable, or your configured path | Working copies, moved originals and recovery material |

Close the previous version before upgrading. On first launch, EncBy copies and verifies an existing `%LOCALAPPDATA%\VideoCompression` profile. Your configured job storage stays where it is. The previous profile remains available for rollback, but later progress is recorded in the new profile only. Use the new launcher consistently.

Use a newer MSI to upgrade an MSI installation. Remove it through **Windows Settings → Apps → Installed apps**. Settings and job storage are retained. The **Install a Copy** option in EncBy creates a manual copy with optional shortcuts.

### Updates from GitHub

Starting with 0.20.52, the per-user Windows installer supports automatic updates. If you use 0.20.51, upgrade once with a newer MSI to get this option. Portable and manually copied builds can still check for releases and open the download page.

- In **App Settings → About**, enable **Automatically download and install updates**. This is off by default. EncBy checks the latest stable release on GitHub at launch and every 24 hours while running.
- To update just once, leave that setting off, choose **Check for Updates**, then **Download and Install on Exit**. You can cancel before exiting.
- From 0.20.53, **What’s new** compares your version with the available release and shows a summary when EncBy is idle. Choose **Download update** to fetch a manual update. Once verified, choose **Install update** to close EncBy and install it, or **Later** to leave it scheduled for your next normal exit. You can reopen the summary or cancel a scheduled update in **App Settings → About**.
- Let work finish and use **Exit**. Closing to the notification area leaves EncBy running. Installation waits for a clean exit with no other installed instance open. EncBy never forces a restart. Open it again normally and check **About** for the result.

EncBy caches the x64 installer under `%LOCALAPPDATA%\EncBy\updates`. It checks the expected asset name, size and SHA-256 digest, then verifies the hash again and checks the MSI product, upgrade code and version before installation. The MSI is unsigned. Both the download and its checksum come from the same GitHub release, so automatic updates rely on the security of that repository.

## Settings, accessibility and privacy

Search **App Settings** to find a control, or search **Settings Guide** for explanations and examples. Choose a theme, keyboard shortcuts, completion sound, startup behaviour and notification-area preferences. Collapse the sidebar and queue for more preview space.

**Turn Off Displays** counts down before turning the screens off. Processing continues. **Shut down when done** is a separate queue option. Leave it off if you want to review results on this PC.

Encoding and repair run locally. Optional subtitle searches contact your configured provider. Update checks contact GitHub on request or when you enable automatic updates. Installing missing tools can also require network access. Review logs and reports for file paths and personal information before sharing them.

## Build from source

Use a Windows x64 developer shell with Rust MSVC, Cargo, Rustfmt, Clippy, the Windows SDK and PowerShell 7.2 or later. MSI packaging also needs the .NET SDK and access to the WiX packages on NuGet. The patched eframe source is included in `vendor`.

```powershell
git clone https://github.com/cantwalkwontrun/EncBy.git
Set-Location EncBy
git switch --detach v0.20.54
.\Build.ps1 -Check
cargo test --locked
.\Build.ps1
.\Package.ps1 -OutputDirectory .\dist
```

The executable is `target\release\EncBy.exe`. Packaging creates the MSI, ZIP and checksums. Choose a fresh output directory for each packaging run. See [CONTRIBUTING.md](./CONTRIBUTING.md) for development and test guidance.

## Licence and acknowledgements

EncBy's original code is available under the [MIT licence](./LICENSE). Third-party code, models and assets retain their own licences. See the [bundled notices](./assets/Third-party%20licences.html), [eframe patch notes](./vendor/eframe-0.33.3/PATCH-NOTES.md) and [Kenney sound credits](./assets/completion-sounds/provenance-en-GB.json).

The interface uses egui and eframe. Processing uses FFmpeg, FFprobe and PowerShell. Local frame generation uses RIFE ncnn Vulkan. MakeMKV is optional and supplied separately.
