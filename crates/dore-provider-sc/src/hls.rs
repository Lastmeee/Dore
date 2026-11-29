//! HLS media playlist inspection (`m3u8-rs`): `#EXT-X-MAP` initialization segment caching,
//! `#EXTINF` cumulative seek map, container detection, and HLS DRM rejection.

use std::time::Duration;

use dore_domain::{ContainerHint, ProviderError, UnavailableReason};
use m3u8_rs::KeyMethod;
use url::Url;

/// Optional byte range (`#EXT-X-BYTERANGE` / `BYTERANGE="length@offset"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRangeSpec {
    /// Slice length in bytes.
    pub length: u64,
    /// Optional byte offset from start of resource.
    pub offset: Option<u64>,
}

/// Initialization map descriptor (`#EXT-X-MAP:URI="..."`) required before decoding fMP4 `.m4s` segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsInitMap {
    /// Resolved absolute URL of the initialization segment (containing MP4 `ftyp` + `moov` boxes).
    pub url: String,
    /// Optional byte-range constraint on the init segment.
    pub byte_range: Option<ByteRangeSpec>,
}

/// Timed media segment entry inside a parsed HLS media playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsSegmentSpec {
    /// Zero-based index in the playlist.
    pub index: usize,
    /// Resolved absolute segment URL.
    pub url: String,
    /// Cumulative playback start offset prior to this segment.
    pub start_offset: Duration,
    /// Segment duration from `#EXTINF`.
    pub duration: Duration,
    /// Optional byte-range slice.
    pub byte_range: Option<ByteRangeSpec>,
    /// Active `#EXT-X-MAP` initialization segment that must precede this segment on cold start or seek.
    pub init_map: Option<HlsInitMap>,
}

/// Parsed SoundCloud HLS media playlist ready for streaming and `#EXTINF`-based random seeking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHlsManifest {
    /// Primary `#EXT-X-MAP` initialization header, if the stream uses fMP4.
    pub primary_init_map: Option<HlsInitMap>,
    /// Ordered media segments with cumulative timestamps.
    pub segments: Vec<HlsSegmentSpec>,
    /// Sum of all `#EXTINF` durations.
    pub total_duration: Duration,
    /// Whether `#EXT-X-ENDLIST` was present (true for VOD SoundCloud tracks).
    pub is_vod_complete: bool,
    /// Detected segment framing / container format.
    pub detected_container: ContainerHint,
}

impl ParsedHlsManifest {
    /// Finds the segment covering `target_position` (or the final segment if `target_position`
    /// is at/past the end of a non-empty playlist), preserving its required `#EXT-X-MAP`.
    #[must_use]
    pub fn segment_for_position(&self, target_position: Duration) -> Option<&HlsSegmentSpec> {
        if self.segments.is_empty() {
            return None;
        }

        self.segments
            .iter()
            .find(|seg| target_position < seg.start_offset.saturating_add(seg.duration))
            .or_else(|| self.segments.last())
    }
}

/// Parses an `.m3u8` HLS media playlist, resolving relative URLs against `manifest_url`,
/// capturing `#EXT-X-MAP` initialization headers, and rejecting `#EXT-X-KEY` DRM streams.
pub fn parse_hls_media_playlist(
    m3u8_text: &str,
    manifest_url: &str,
    fallback_container: ContainerHint,
) -> Result<ParsedHlsManifest, ProviderError> {
    let (_, playlist) = m3u8_rs::parse_media_playlist(m3u8_text.as_bytes()).map_err(|err| {
        ProviderError::ApiChanged(format!("не удалось разобрать HLS-манифест m3u8: {err}"))
    })?;

    let base_url = Url::parse(manifest_url).ok();
    let mut active_map: Option<HlsInitMap> = None;
    let mut primary_init_map: Option<HlsInitMap> = None;
    let mut cumulative = Duration::ZERO;
    let mut segments = Vec::with_capacity(playlist.segments.len());

    for (index, seg) in playlist.segments.iter().enumerate() {
        // Any non-NONE `#EXT-X-KEY` means encrypted HLS / SoundCloud Go+ DRM
        if let Some(key) = &seg.key
            && !matches!(key.method, KeyMethod::None)
        {
            return Err(ProviderError::Unavailable(UnavailableReason::DrmProtected));
        }

        if let Some(map_tag) = &seg.map {
            let resolved_map_url = resolve_against_base(base_url.as_ref(), &map_tag.uri);
            let init = HlsInitMap {
                url: resolved_map_url,
                byte_range: map_tag.byte_range.as_ref().map(|br| ByteRangeSpec {
                    length: br.length,
                    offset: br.offset,
                }),
            };
            if primary_init_map.is_none() {
                primary_init_map = Some(init.clone());
            }
            active_map = Some(init);
        }

        let dur_secs = f64::from(seg.duration).max(0.0);
        let duration = if dur_secs.is_finite() {
            Duration::from_secs_f64(dur_secs)
        } else {
            Duration::ZERO
        };

        let seg_url = resolve_against_base(base_url.as_ref(), &seg.uri);
        let byte_range = seg.byte_range.as_ref().map(|br| ByteRangeSpec {
            length: br.length,
            offset: br.offset,
        });

        segments.push(HlsSegmentSpec {
            index,
            url: seg_url,
            start_offset: cumulative,
            duration,
            byte_range,
            init_map: active_map.clone(),
        });

        cumulative = cumulative.saturating_add(duration);
    }

    if segments.is_empty() {
        return Err(ProviderError::ApiChanged(
            "HLS-манифест не содержит ни одного медиа-сегмента".to_owned(),
        ));
    }

    let detected_container = infer_hls_container(
        primary_init_map.as_ref(),
        segments.first().map(|s| s.url.as_str()),
        fallback_container,
    );

    Ok(ParsedHlsManifest {
        primary_init_map,
        segments,
        total_duration: cumulative,
        is_vod_complete: playlist.end_list,
        detected_container,
    })
}

fn resolve_against_base(base: Option<&Url>, raw_uri: &str) -> String {
    let trimmed = raw_uri.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return trimmed.to_owned();
    }
    base.and_then(|b| b.join(trimmed).ok())
        .map_or_else(|| trimmed.to_owned(), Into::into)
}

fn infer_hls_container(
    init_map: Option<&HlsInitMap>,
    first_segment_url: Option<&str>,
    fallback: ContainerHint,
) -> ContainerHint {
    if init_map.is_some() {
        return ContainerHint::Mp4;
    }

    if let Some(seg_url) = first_segment_url {
        let path_part = seg_url
            .split('?')
            .next()
            .unwrap_or(seg_url)
            .to_ascii_lowercase();
        if path_part.ends_with(".m4s") || path_part.ends_with(".mp4") || path_part.ends_with(".m4a")
        {
            return ContainerHint::Mp4;
        }
        if path_part.ends_with(".aac") {
            return ContainerHint::Adts;
        }
        if path_part.ends_with(".mp3") {
            return ContainerHint::Mp3;
        }
        if path_part.ends_with(".opus") || path_part.ends_with(".ogg") {
            return ContainerHint::Ogg;
        }
    }

    fallback
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn parses_fmp4_ext_x_map_and_resolves_seek_segments() {
        let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:10
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-MAP:URI=\"init-0.mp4\"
#EXTINF:9.984,
seg-0.m4s?token=abc
#EXTINF:9.984,
seg-1.m4s?token=abc
#EXTINF:4.512,
seg-2.m4s?token=abc
#EXT-X-ENDLIST
";

        let parsed = parse_hls_media_playlist(
            m3u8,
            "https://cf-hls-aac-media.sndcdn.com/playlist/track99.m3u8",
            ContainerHint::Adts,
        )
        .unwrap();

        assert_eq!(parsed.detected_container, ContainerHint::Mp4);
        assert!(parsed.is_vod_complete);
        assert_eq!(parsed.segments.len(), 3);

        let init = parsed.primary_init_map.as_ref().unwrap();
        assert_eq!(
            init.url,
            "https://cf-hls-aac-media.sndcdn.com/playlist/init-0.mp4"
        );

        // Seeking to 12.5s lands in segment 1 and still carries the cached `#EXT-X-MAP` init segment!
        let seek_target = parsed
            .segment_for_position(Duration::from_millis(12_500))
            .unwrap();
        assert_eq!(seek_target.index, 1);
        assert_eq!(
            seek_target.url,
            "https://cf-hls-aac-media.sndcdn.com/playlist/seg-1.m4s?token=abc"
        );
        assert_eq!(seek_target.init_map.as_ref(), Some(init));
    }

    #[test]
    fn rejects_encrypted_hls_playlists_as_drm_protected() {
        let drm_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:5
#EXT-X-TARGETDURATION:10
#EXT-X-KEY:METHOD=AES-128,URI=\"https://api-v2.soundcloud.com/keys/1\"
#EXTINF:10.0,
seg-0.ts
#EXT-X-ENDLIST
";
        let err = parse_hls_media_playlist(
            drm_m3u8,
            "https://cf-hls-media.sndcdn.com/drm.m3u8",
            ContainerHint::Mp3,
        )
        .unwrap_err();

        assert_eq!(
            err,
            ProviderError::Unavailable(UnavailableReason::DrmProtected)
        );
    }
}
