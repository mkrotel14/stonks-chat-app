//! Local-file and direct-URL metadata, plus the installed extractor's lifecycle.
#[path = "media_helper.rs"]
pub(super) mod media_helper;

use self::media_helper::{
    capture, executable, process, Helper, ToolFailure, MAX_EXTRACTOR_BYTES, YOUTUBE_UNAVAILABLE,
};
use super::protocol::{public_source_url, MediaMode, MAX_QUEUE_ITEMS};
use crate::shared_media::diagnostics;
use serde::Deserialize;
use std::{path::PathBuf, process::Stdio, time::Duration};

#[derive(Clone, Deserialize)]
pub(super) struct ResolvedMedia {
    pub(super) title: String,
    pub(super) artist: Option<String>,
    pub(super) stream_url: String,
    pub(super) separate_audio_url: Option<String>,
    pub(super) transfer_url: Option<String>,
    pub(super) source_url: String,
    pub(super) artwork_url: Option<String>,
    pub(super) duration_seconds: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct ResolvedCollectionEntry {
    pub(super) title: String,
    pub(super) playback_source: String,
    pub(super) source_url: String,
    pub(super) artwork_url: Option<String>,
}

pub(super) fn is_collection_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return false;
    }
    let has_video = if url.host_str() == Some("youtu.be") {
        url.path_segments()
            .and_then(|mut segments| segments.next())
            .is_some_and(|id| !id.is_empty())
    } else {
        url.path() == "/watch"
            && url
                .query_pairs()
                .any(|(key, value)| key == "v" && !value.is_empty())
    };
    // YouTube radio mixes can return no entries in flat-playlist mode.
    // Play the seed video instead of importing the generated mix.
    let radio_track = has_video && is_youtube_url(value);
    url.query_pairs().any(|(key, value)| {
        key == "list" && !value.is_empty() && !(radio_track && value.starts_with("RD"))
    }) || url.path_segments().is_some_and(|mut segments| {
        segments.any(|segment| {
            matches!(
                segment.to_ascii_lowercase().as_str(),
                "playlist" | "playlists" | "album" | "albums" | "set" | "sets"
            )
        })
    })
}

pub(super) fn is_youtube_url(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    matches!(
        url.host_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
    )
}

pub(super) async fn resolve_media(
    requested: &str,
    local_file: bool,
) -> Result<ResolvedMedia, String> {
    resolve_for_mode(requested, local_file, MediaMode::Music).await
}

pub(super) async fn resolve_for_mode(
    requested: &str,
    local_file: bool,
    mode: MediaMode,
) -> Result<ResolvedMedia, String> {
    if local_file {
        let path = PathBuf::from(requested);
        if !path.is_file() {
            return Err("The selected media file is no longer available.".into());
        }
        let title = path
            .file_stem()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or(match mode {
                MediaMode::Music => "Local audio",
                MediaMode::Video => "Local video",
            })
            .to_owned();
        return Ok(ResolvedMedia {
            title,
            artist: None,
            transfer_url: None,
            stream_url: path.to_string_lossy().into_owned(),
            separate_audio_url: None,
            source_url: "Local file".into(),
            artwork_url: None,
            duration_seconds: None,
        });
    }
    let parsed = url::Url::parse(requested).map_err(|_| "The media URL is invalid.".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("The media URL is invalid.".into());
    }
    if !is_youtube_url(requested) {
        let title = parsed.host_str().unwrap_or("Media stream").to_owned();
        return Ok(ResolvedMedia {
            title,
            artist: None,
            transfer_url: None,
            stream_url: requested.into(),
            separate_audio_url: None,
            source_url: public_source_url(requested),
            artwork_url: None,
            duration_seconds: None,
        });
    }

    let mode_arg = match mode {
        MediaMode::Music => "music",
        MediaMode::Video => "video",
    };
    let (helper, deno) = youtube_tools(mode_arg).await?;
    let mut args = helper
        .plan(&["plan-youtube", mode_arg, &deno, requested])
        .await
        .map_err(|error| {
            diagnostics::record(format_args!(
                "helper.youtube_plan mode={mode_arg} outcome={:?}",
                error.kind()
            ));
            "The media resolver is unavailable."
        })?;
    ensure_format_check(&mut args);
    let raw = extract_metadata(args, Duration::from_secs(45), mode_arg)
        .await
        .map_err(|error| match error {
            ExtractError::Timeout => "The media resolver timed out.",
            ExtractError::Unavailable => "The media resolver is unavailable.",
            ExtractError::Failed if mode == MediaMode::Video => "Could not find a playable YouTube video stream. The source may be unavailable or restricted.",
            ExtractError::Failed => "The media resolver could not load this track.",
        })?;
    let media = helper
        .parse(
            &["parse-youtube", mode_arg, requested],
            &raw,
            "The media resolver returned invalid metadata.",
            &[
                "The media resolver did not return an audio stream.",
                "The media resolver did not return a video stream.",
            ],
        )
        .await;
    diagnostics::record(format_args!(
        "helper.youtube_metadata mode={mode_arg} valid={}",
        media.is_ok()
    ));
    media.map_err(str::to_owned)
}

async fn youtube_tools(mode: &'static str) -> Result<(Helper, String), &'static str> {
    let helper = Helper::connect().await.map_err(|error| {
        diagnostics::record(format_args!(
            "helper.connect mode={mode} outcome={:?}",
            error.kind()
        ));
        YOUTUBE_UNAVAILABLE
    })?;
    let deno = executable("deno")
        .and_then(|path| {
            path.into_os_string()
                .into_string()
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))
        })
        .map_err(|error| {
            diagnostics::record(format_args!(
                "deno.unavailable mode={mode} outcome={:?}",
                error.kind()
            ));
            YOUTUBE_UNAVAILABLE
        })?;
    Ok((helper, deno))
}

fn ensure_format_check(args: &mut Vec<String>) {
    // Protocol 1 helpers shipped before this change only check video. Do not
    // require a module reinstall to verify audio formats before handing them to FFmpeg.
    if !args.iter().any(|arg| arg == "--check-formats") {
        args.insert(0, "--check-formats".into());
    }
}

pub(super) async fn resolve_collection(
    requested: &str,
) -> Result<Vec<ResolvedCollectionEntry>, String> {
    if !is_collection_url(requested) {
        return Err("The playlist or album URL is invalid.".into());
    }
    let (helper, deno) = youtube_tools("collection").await?;
    let playlist_end = (MAX_QUEUE_ITEMS + 1).to_string();
    let args = helper
        .plan(&["plan-collection", &playlist_end, &deno, requested])
        .await
        .map_err(|_| "The playlist resolver is unavailable.")?;
    let raw = extract_metadata(args, Duration::from_secs(90), "collection")
        .await
        .map_err(|error| match error {
            ExtractError::Timeout => "The playlist resolver timed out.",
            ExtractError::Unavailable => "The playlist resolver is unavailable.",
            ExtractError::Failed => "The playlist or album could not be loaded.",
        })?;
    let entries: Vec<ResolvedCollectionEntry> = helper
        .parse(
            &["parse-collection"],
            &raw,
            "The playlist resolver returned invalid metadata.",
            &[
                "The URL does not contain a playlist or album.",
                "The playlist or album is empty.",
                super::commands::QUEUE_FULL_ERROR,
                "The playlist contains an unavailable track.",
                "The playlist contains an invalid track.",
            ],
        )
        .await?;
    if entries.is_empty() {
        return Err("The playlist or album is empty.".into());
    }
    if entries.len() > MAX_QUEUE_ITEMS {
        return Err(super::commands::QUEUE_FULL_ERROR.into());
    }
    Ok(entries)
}

enum ExtractError {
    Timeout,
    Unavailable,
    Failed,
}

async fn extract_metadata(
    args: Vec<String>,
    deadline: Duration,
    mode: &'static str,
) -> Result<Vec<u8>, ExtractError> {
    let path = executable("yt-dlp").map_err(|error| {
        diagnostics::record(format_args!(
            "yt_dlp.unavailable mode={mode} outcome={:?}",
            error.kind()
        ));
        ExtractError::Unavailable
    })?;
    let mut command = process(&path);
    command.args(args).stderr(Stdio::piped());
    let start = std::time::Instant::now();
    let output = tokio::time::timeout(deadline, capture(command, None, MAX_EXTRACTOR_BYTES))
        .await
        .map_err(|_| {
            diagnostics::record(format_args!("yt_dlp.timeout mode={mode}"));
            ExtractError::Timeout
        })?
        .map_err(|error| {
            diagnostics::record(format_args!(
                "yt_dlp.io_failed mode={mode} outcome={:?}",
                error.kind()
            ));
            match error.kind() {
                std::io::ErrorKind::InvalidData => ExtractError::Failed,
                _ => ExtractError::Unavailable,
            }
        })?;
    let elapsed_ms = start.elapsed().as_millis();
    if !output.status.success() {
        let reason = ToolFailure::classify(&output.stderr);
        diagnostics::record(format_args!(
            "yt_dlp.failed mode={mode} elapsed_ms={elapsed_ms} exit={:?} reason={reason:?}",
            output.status.code()
        ));
        return Err(ExtractError::Failed);
    }
    diagnostics::record(format_args!(
        "yt_dlp.ok mode={mode} elapsed_ms={elapsed_ms}"
    ));
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_and_direct_metadata_do_not_require_media_tools() {
        let local = tempfile::Builder::new()
            .prefix("track")
            .suffix(".wav")
            .tempfile()
            .unwrap();
        let path = local.path().to_str().unwrap();
        let media = resolve_media(path, true).await.unwrap();
        assert_eq!(media.stream_url, path);
        assert_eq!(media.source_url, "Local file");
        assert_eq!(
            media.title,
            local.path().file_stem().unwrap().to_str().unwrap()
        );
        let url = "https://example.com/path/stream?signature=private";
        let media = resolve_for_mode(url, false, MediaMode::Video)
            .await
            .unwrap();
        assert_eq!(media.stream_url, url);
        assert_eq!(media.source_url, "https://example.com/");
        assert_eq!(media.title, "example.com");
        assert_eq!(media.transfer_url, None);
    }

    #[tokio::test]
    #[ignore = "requires the installed media helper; parses offline fixtures only"]
    async fn helper_metadata_matches_app_types_and_keeps_locators_private() {
        let helper = Helper::connect().await.unwrap();
        let page = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let video = "https://example.com/video?signature=private";
        let audio = "https://example.com/audio?signature=private";
        let raw = serde_json::json!({
            "webpage_url": page, "availability": "public", "duration": 12.6,
            "requested_formats": [
                { "url": audio, "vcodec": "none", "acodec": "opus" },
                { "url": video, "vcodec": "vp9", "acodec": "none" }
            ]
        })
        .to_string();
        let media: ResolvedMedia = helper
            .parse(
                &["parse-youtube", "video", page],
                raw.as_bytes(),
                "invalid fixture",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(media.stream_url, video);
        assert_eq!(media.separate_audio_url.as_deref(), Some(audio));
        assert_eq!(media.source_url, "https://www.youtube.com/");
        assert_eq!(media.transfer_url.as_deref(), Some(page));
        assert_eq!(media.duration_seconds, Some(13));

        let entries: Vec<ResolvedCollectionEntry> = helper.parse(
            &["parse-collection"],
            br#"{"original_url":"https://www.youtube.com/playlist?list=ordered","entries":[{"id":"first","title":"First"},{"webpage_url":"https://www.youtube.com/watch?v=second&token=private","title":"Second"}]}"#,
            "invalid fixture",
            &[],
        ).await.unwrap();
        assert_eq!(
            entries[0].playback_source,
            "https://www.youtube.com/watch?v=first"
        );
        assert_eq!(entries[1].title, "Second");
        assert!(entries[1].playback_source.contains("token=private"));
        assert_eq!(entries[1].source_url, "https://www.youtube.com/");
    }

    #[test]
    fn older_helpers_get_format_validation_without_duplicating_it() {
        let mut args = vec![
            "--dump-single-json".to_owned(),
            "https://youtu.be/example".into(),
        ];
        ensure_format_check(&mut args);
        ensure_format_check(&mut args);
        assert_eq!(
            args,
            [
                "--check-formats",
                "--dump-single-json",
                "https://youtu.be/example"
            ]
        );
    }

    #[test]
    fn recognizes_playlist_and_album_urls_without_treating_tracks_as_collections() {
        assert!(is_collection_url("https://youtube.com/watch?v=a&list=b"));
        assert!(is_collection_url("https://example.com/albums/example"));
        assert!(!is_collection_url("https://youtu.be/abc"));
        assert!(!is_collection_url("not a url"));
    }

    #[test]
    fn plays_youtube_radio_seed_without_importing_the_mix() {
        assert!(!is_collection_url(
            "https://music.youtube.com/watch?v=jNQXAC9IVRw&list=RDAMVMjNQXAC9IVRw"
        ));
        assert!(!is_collection_url(
            "https://youtu.be/jNQXAC9IVRw?list=RDjNQXAC9IVRw"
        ));
        assert!(is_collection_url(
            "https://www.youtube.com/playlist?list=RDjNQXAC9IVRw"
        ));
        assert!(is_collection_url(
            "https://music.youtube.com/playlist?list=OLAK5uy_example"
        ));
        assert!(is_collection_url(
            "https://www.youtube.com/watch?v=a&list=PLexample"
        ));
        assert!(is_collection_url(
            "https://example.com/watch?v=a&list=RDexample"
        ));
    }

    #[test]
    fn recognizes_supported_youtube_hosts_only() {
        assert!(is_youtube_url("https://youtu.be/abc"));
        assert!(is_youtube_url("https://music.youtube.com/watch?v=abc"));
        assert!(!is_youtube_url(
            "https://youtube.com.evil.example/watch?v=abc"
        ));
        assert!(!is_youtube_url("https://example.com/audio.mp3"));
    }
}
