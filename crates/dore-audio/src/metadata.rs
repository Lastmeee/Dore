//! Local audio file metadata probing via `symphonia`.

use std::fs::File;
use std::path::Path;

use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, StandardTag};

use crate::decoder::{AudioDecoderSession, AudioError};

/// Supported local audio file extensions (lowercase).
pub const SUPPORTED_LOCAL_AUDIO_EXTENSIONS: &[&str] =
    &["mp3", "flac", "m4a", "mp4", "aac", "ogg", "opus", "wav"];

/// Returns `true` when `path` has a supported audio extension.
#[must_use]
pub fn is_supported_local_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            let lower = ext.to_ascii_lowercase();
            SUPPORTED_LOCAL_AUDIO_EXTENSIONS.contains(&lower.as_str())
        })
}

/// Extracted metadata for a local audio file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTrackMetadata {
    /// Track title (tag or filename fallback).
    pub title: String,
    /// Primary artist (tag or `"Локальный файл"`).
    pub artist: String,
    /// Optional album title.
    pub album: Option<String>,
    /// Track duration in milliseconds (`0` if unknown).
    pub duration_ms: u64,
    /// Human-readable codec label (`"FLAC"`, `"MP3"`, `"AAC"`, etc.).
    pub codec_label: String,
    /// File size on disk in bytes.
    pub file_size_bytes: u64,
}

/// Probes `path` using Symphonia to extract tags, duration, and codec label.
pub fn probe_local_audio_file(path: &Path) -> Result<LocalTrackMetadata, AudioError> {
    let meta = std::fs::metadata(path).map_err(|e| AudioError::Io(e.to_string()))?;
    let file_size_bytes = meta.len();

    let ext_lower = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    // First verify decodability, duration, and codec name via AudioDecoderSession
    let file_dec = File::open(path).map_err(|e| AudioError::Io(e.to_string()))?;
    let dec_session = AudioDecoderSession::open(
        Box::new(file_dec),
        None,
        (!ext_lower.is_empty()).then_some(ext_lower.as_str()),
    )?;
    let info = dec_session.info().clone();
    let duration_ms = info
        .duration
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0);
    let codec_label = match info.decoder_name.to_ascii_lowercase().as_str() {
        "flac" => "FLAC".to_owned(),
        "mp3" => "MP3".to_owned(),
        "aac" => "AAC".to_owned(),
        "libopus" | "opus" => "OPUS".to_owned(),
        "vorbis" => "VORBIS".to_owned(),
        "pcm" => "WAV".to_owned(),
        other if !other.is_empty() => other.to_ascii_uppercase(),
        _ if !ext_lower.is_empty() => ext_lower.to_ascii_uppercase(),
        _ => "AUDIO".to_owned(),
    };
    drop(dec_session);

    // Read container metadata tags
    let mut title: Option<String> = None;
    let mut artist: Option<String> = None;
    let mut album: Option<String> = None;

    if let Ok(file_meta) = File::open(path) {
        let mut hint = Hint::new();
        if !ext_lower.is_empty() {
            hint.with_extension(&ext_lower);
        }
        let mss = MediaSourceStream::new(Box::new(file_meta), Default::default());
        if let Ok(mut format) = symphonia::default::get_probe().probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        ) && format.default_track(TrackType::Audio).is_some()
        {
            let log = format.metadata();
            if let Some(rev) = log.current() {
                for tag in &rev.media.tags {
                    match &tag.std {
                        Some(StandardTag::TrackTitle(v)) if title.is_none() => {
                            let s = v.trim();
                            if !s.is_empty() {
                                title = Some(s.to_owned());
                            }
                        }
                        Some(StandardTag::Artist(v) | StandardTag::AlbumArtist(v))
                            if artist.is_none() =>
                        {
                            let s = v.trim();
                            if !s.is_empty() {
                                artist = Some(s.to_owned());
                            }
                        }
                        Some(StandardTag::Album(v)) if album.is_none() => {
                            let s = v.trim();
                            if !s.is_empty() {
                                album = Some(s.to_owned());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Локальный трек");

    let (fallback_artist, fallback_title) = if let Some((a, t)) = stem.split_once(" - ") {
        (a.trim().to_owned(), t.trim().to_owned())
    } else {
        ("Локальный файл".to_owned(), stem.to_owned())
    };

    Ok(LocalTrackMetadata {
        title: title.unwrap_or(fallback_title),
        artist: artist.unwrap_or(fallback_artist),
        album,
        duration_ms,
        codec_label,
        file_size_bytes,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn probes_workspace_audio_fixtures() {
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        for (file, expected_codec) in [
            ("tone.flac", "FLAC"),
            ("tone.mp3", "MP3"),
            ("tone.m4a", "AAC"),
            ("tone.opus", "OPUS"),
        ] {
            let path = fixtures.join(file);
            assert!(is_supported_local_audio_path(&path));
            let meta = probe_local_audio_file(&path).unwrap();
            assert_eq!(meta.codec_label, expected_codec);
            assert!(meta.file_size_bytes > 0);
            assert!(meta.duration_ms > 0);
        }
    }
}
