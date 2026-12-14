// Language: en-GB
//! Output-container controls and guidance. This page never starts a job.
use crate::model::Settings;
use crate::settings_guide::{FORMAT, Topic, section};

pub(crate) fn container_name(settings: &Settings) -> &'static str {
    match settings.container.as_str() {
        "mp4" => "MP4 (.mp4)",
        "mkv" => "Matroska (.mkv)",
        _ => "Keep original",
    }
}

pub(crate) fn add_topics(topics: &mut Vec<Topic>, settings: &Settings) {
    const GROUP: &str = "Formats & tracks";
    section(topics, GROUP, FORMAT, |topic| {
        topic.value("Current container", container_name(settings).to_owned());
        topic.text("Change it under Compression > Encoding > Container.");
        topic.text("Choose Keep Original to retain the file type. For broad playback support, consider MP4. MKV offers more flexibility for multiple audio and subtitle tracks.");
        topic.note("See Codec & container for the difference between file type and video encoding, or select MP4 or MKV for compatibility details.");
    });
    section(topics, GROUP, "Codec & container", |topic| {
        let codec = match settings.advanced_encoding.video_codec.as_str() {
            "h264" => "H.264 / AVC",
            "av1" => "AV1",
            _ => "HEVC / H.265",
        };
        topic.value("Video codec", codec.to_owned());
        topic.text("The codec compresses the picture. H.264, HEVC and AV1 have different compatibility and processing requirements. The CPU or hardware encoder is selected separately on Compression. Selecting MP4 or MKV does not change the chosen codec or quality controls.");
        topic.text("The container holds the encoded video together with audio, subtitles and other supported information. Changing the container alone does not improve picture or sound quality, and it is not the main source of space savings.");
        topic.note("With Matroska selected, compatible HEVC or AV1 picture and sound can be copied from MP4. Resizing, frame-rate reduction and other processing can require a fresh encode.",
        );
        topic.link(
            "FFmpeg: encoding, stream copying and containers",
            "https://ffmpeg.org/ffmpeg.html#Detailed-description",
        );
    });

    section(topics, GROUP, "MP4: what to expect", |topic| {
        topic.text("Choose this when MP4 is required by the selected player or workflow. The extension does not establish the video codec or guarantee playback on older devices. H.264 with AAC is a practical starting point when broad compatibility matters.");
        topic.text("MP4 accepts a different set of stream formats from MKV. A source subtitle, audio or data track may not be suitable for direct copying into MP4. Audio conversion requires an explicit choice; unsupported subtitles and other required streams are not silently discarded to make the file fit.");
        topic.text("When the existing streams cannot be preserved in the selected container, that conversion fails safely. Read the log, then keep the original container or try MKV after reviewing a new sample.");
        topic.note("Expect the filename extension to become .mp4. The title portion and relative subfolder structure are retained.",
        );
        topic.link(
            "FFmpeg: MOV/MP4 container documentation",
            "https://ffmpeg.org/ffmpeg-formats.html",
        );
    });

    section(topics, GROUP, "MKV: what to expect", |topic| {
        topic.text("Matroska is designed to carry video, multiple audio and subtitle streams, chapters and metadata. It is a useful starting choice for films or recordings with several tracks.");
        topic.text("MKV can accommodate many stream formats, but it cannot carry every possible source stream through this app. The engine still checks the output and can refuse an unsupported combination.");
        topic.text("VLC lists support for both MKV and MP4. Compatibility with another mobile, TV or editing application depends on its container and codec support, so play the sample in the intended playback application.");
        topic.note("Expect the filename extension to become .mkv. Changing the container does not make the selected codec easier for a device to decode.",
        );
        topic.link(
            "Matroska: container, tracks and chapters",
            "https://www.matroska.org/technical/basics.html",
        );
        topic.link(
            "VideoLAN: VLC playback formats",
            "https://images.videolan.org/vlc/features.html",
        );
    });

    section(topics, GROUP, "Names, replacements & collisions", |topic| {
        topic.text("Keep original preserves the complete filename and extension. Selecting another container keeps the base name and changes the extension only when needed: Holiday.mov becomes Holiday.mp4, or Holiday.mp4 becomes Holiday.mkv.");
        topic.text("In a replacement mode, an accepted, verified result is returned beside the original location under the selected extension. New separate-copy runs preserve the source folder beneath an explicitly selected output, followed by its relative subfolders. Saved recovery operations retain their recorded destinations.");
        topic.warning("A changed extension changes the file path. Playlists, media-library entries, sidecar references or shortcuts may need updating.");
        topic.text("The app refuses conflicting output paths rather than overwriting an unrelated file. For example, Film.mp4 and Film.mkv in the same folder would both target Film.mp4 when MP4 is selected. Resolve the conflict or keep the original container.");
        topic.note("A sample is a separate review copy and leaves its source original in place. Check the new container on the intended playback device before choosing it for the library.",
        );
    });

    section(topics, GROUP, "Audio, subtitles & preservation", |topic| {
        topic.text("Audio passthrough retains supported audio without re-encoding. AAC or Opus conversion and an optional channel mixdown are explicit compression settings. Merely changing the container does not enable them, burn subtitles or remove tracks.");
        topic.text("Unsupported inputs, preservation checks, minimum-saving rules and storage checks still apply. A different container does not override them. If a conversion fails after originals have been moved locally, controlled recovery restores the original files; if restoration is blocked, retain the working folder and read the recovery log.");
        topic.note("Recommendation: leave Keep original selected unless a specific playback or library requirement applies. Use a sample to check picture quality, sound, seeking, audio synchronisation, subtitles and chapters before processing a bulk run.",
        );
    });
}
