//! Resolved media stream descriptors, codecs, containers, and stream encryption parameters.

use std::fmt;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::models::Loudness;
use crate::secret::REDACTED_PLACEHOLDER;

/// Audio codec inside a resolved media stream.
///
/// Note: HE-AAC is intentionally excluded per architecture section 3 & 10.3
/// because `symphonia` only decodes AAC-LC; Opus is handled via bundled `libopus` fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    /// Free Lossless Audio Codec (`symphonia`).
    Flac,
    /// Advanced Audio Coding Low Complexity (`symphonia`).
    AacLc,
    /// MPEG-1/2 Audio Layer III (`symphonia`).
    Mp3,
    /// Opus audio (`libopus` static fallback).
    Opus,
    /// Ogg Vorbis (`symphonia`).
    Vorbis,
}

/// Media container / framing hint passed to the demuxer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerHint {
    /// Raw MPEG audio frames / ID3v2 (`mp3`).
    Mp3,
    /// Audio Data Transport Stream AAC frames (`adts`).
    Adts,
    /// Native `.flac` stream (`flac`).
    Flac,
    /// ISO Base Media File Format / fMP4 (`mp4` / `m4a`).
    Mp4,
    /// Ogg bitstream container (`ogg`).
    Ogg,
}

/// On-the-fly stream cipher parameters for encrypted progressive streams.
#[derive(Clone, PartialEq, Eq)]
pub enum StreamEncryption {
    /// Yandex Music `transport = "encraw"` AES-128-CTR stream encryption.
    Aes128Ctr {
        /// Raw 128-bit AES key (redacted in `Debug` output).
        key: [u8; 16],
        /// 128-bit initial counter / IV block.
        iv: [u8; 16],
    },
}

impl fmt::Debug for StreamEncryption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Aes128Ctr { iv, .. } => f
                .debug_struct("Aes128Ctr")
                .field("key", &REDACTED_PLACEHOLDER)
                .field("iv", iv)
                .finish(),
        }
    }
}

/// Network delivery protocol of a resolved audio stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamSource {
    /// Direct HTTP stream supporting `Range` byte requests (Yandex Music; SoundCloud progressive).
    Progressive {
        /// Signed direct stream URL.
        url: String,
        /// Optional stream cipher (decrypted on read into the decoder thread; cached encrypted on disk).
        encryption: Option<StreamEncryption>,
        /// Demuxer container hint.
        container: ContainerHint,
        /// Total stream byte length if known ahead of time.
        content_length: Option<u64>,
    },
    /// Segmented HTTP Live Streaming playlist (SoundCloud), supporting `#EXT-X-MAP` init segments.
    Hls {
        /// Signed HLS `.m3u8` media playlist URL.
        manifest_url: String,
        /// Segment container hint (`Adts`, `Mp3`, `Mp4`, `Ogg`).
        container: ContainerHint,
    },
}

/// Ready-to-play stream descriptor returned by [`crate::MusicProvider::resolve_stream`].
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedStream {
    /// Delivery source and transport details.
    pub source: StreamSource,
    /// Underlying audio codec.
    pub codec: AudioCodec,
    /// Nominal bitrate in kbps (`None` if variable/unknown lossless).
    pub bitrate_kbps: Option<u32>,
    /// Expiration timestamp of the signed URL for proactive re-resolution.
    pub expires_at: Option<DateTime<Utc>>,
    /// Provider-supplied loudness metadata (e.g. Yandex `r128`), if available.
    pub loudness: Option<Loudness>,
}

impl ResolvedStream {
    /// Returns `true` if `expires_at` is set and falls at or before `now + safety_margin`.
    #[must_use]
    pub fn is_expired_at(&self, now: DateTime<Utc>, safety_margin: Duration) -> bool {
        let Some(expires_at) = self.expires_at else {
            return false;
        };
        let threshold = chrono::Duration::from_std(safety_margin)
            .ok()
            .and_then(|margin| now.checked_add_signed(margin))
            .unwrap_or(now);
        expires_at <= threshold
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn stream_encryption_debug_redacts_aes_key() {
        let enc = StreamEncryption::Aes128Ctr {
            key: [0xAA; 16],
            iv: [0x01; 16],
        };
        let debug_repr = format!("{enc:?}");

        assert!(debug_repr.contains("[REDACTED]"));
        assert!(!debug_repr.contains("170")); // 0xAA = 170 must never appear
    }

    #[test]
    fn checks_stream_expiration_with_safety_margin() {
        let expires = Utc.with_ymd_and_hms(2026, 11, 30, 12, 0, 0).unwrap();
        let stream = ResolvedStream {
            source: StreamSource::Hls {
                manifest_url: "https://cf-hls-media.sndcdn.com/playlist.m3u8".to_owned(),
                container: ContainerHint::Mp4,
            },
            codec: AudioCodec::AacLc,
            bitrate_kbps: Some(256),
            expires_at: Some(expires),
            loudness: None,
        };

        let well_before = Utc.with_ymd_and_hms(2026, 11, 30, 11, 55, 0).unwrap();
        assert!(!stream.is_expired_at(well_before, Duration::from_secs(30)));

        let within_margin = Utc.with_ymd_and_hms(2026, 11, 30, 11, 59, 45).unwrap();
        assert!(stream.is_expired_at(within_margin, Duration::from_secs(30)));
    }
}
