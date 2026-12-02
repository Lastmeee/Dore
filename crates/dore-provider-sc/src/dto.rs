//! Tolerant (`#[serde(default)]`) SoundCloud API v2 DTOs and transcoding selection rules.

use dore_domain::{
    Album, AudioCodec, ContainerHint, QualityPreference, TrackAvailability, TrackUri,
    UnavailableReason, UnifiedTrack,
};
use serde::Deserialize;

use crate::metadata::{clean_soundcloud_metadata, upgrade_soundcloud_artwork_url};

/// Flexible numeric/string ID for SoundCloud entities.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(untagged)]
pub enum ScFlexId {
    Uint(u64),
    Int(i64),
    String(String),
}

impl ScFlexId {
    #[must_use]
    pub fn into_non_empty_string(self) -> Option<String> {
        let s = match self {
            Self::Uint(n) => n.to_string(),
            Self::Int(n) => n.to_string(),
            Self::String(s) => s,
        };
        if s.trim().is_empty() { None } else { Some(s) }
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ScSearchResponseDto {
    #[serde(default)]
    pub collection: Vec<ScTrackDto>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ScUserDto {
    #[serde(default)]
    pub id: Option<ScFlexId>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub full_name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ScPublisherMetadataDto {
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album_title: Option<String>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub explicit: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ScMediaDto {
    #[serde(default)]
    pub transcodings: Vec<ScTranscodingDto>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ScTranscodingFormatDto {
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub mime_type: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ScTranscodingDto {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub snipped: bool,
    #[serde(default)]
    pub format: ScTranscodingFormatDto,
    #[serde(default)]
    pub quality: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ScStreamUrlDto {
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ScTrackDto {
    #[serde(default)]
    pub id: Option<ScFlexId>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub full_duration: Option<u64>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub streamable: Option<bool>,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub playback_count: Option<u64>,
    #[serde(default)]
    pub likes_count: Option<u64>,
    #[serde(default)]
    pub user: Option<ScUserDto>,
    #[serde(default)]
    pub publisher_metadata: Option<ScPublisherMetadataDto>,
    #[serde(default)]
    pub media: Option<ScMediaDto>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ScPlaylistTrackSlotDto {
    #[serde(default)]
    pub id: Option<ScFlexId>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub full_duration: Option<u64>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub streamable: Option<bool>,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub playback_count: Option<u64>,
    #[serde(default)]
    pub likes_count: Option<u64>,
    #[serde(default)]
    pub user: Option<ScUserDto>,
    #[serde(default)]
    pub publisher_metadata: Option<ScPublisherMetadataDto>,
    #[serde(default)]
    pub media: Option<ScMediaDto>,
}

pub(crate) enum ScResolvedSlot {
    Full(Box<UnifiedTrack>),
    StubId(String),
}

impl ScPlaylistTrackSlotDto {
    pub(crate) fn into_slot(self) -> Option<ScResolvedSlot> {
        let has_full_payload = self
            .title
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
            && self.media.is_some();
        if has_full_payload {
            let full = ScTrackDto {
                id: self.id,
                title: self.title,
                duration: self.duration,
                full_duration: self.full_duration,
                artwork_url: self.artwork_url,
                streamable: self.streamable,
                policy: self.policy,
                playback_count: self.playback_count,
                likes_count: self.likes_count,
                user: self.user,
                publisher_metadata: self.publisher_metadata,
                media: self.media,
            };
            full.into_unified_track().map(|t| ScResolvedSlot::Full(Box::new(t)))
        } else {
            self.id
                .and_then(ScFlexId::into_non_empty_string)
                .map(ScResolvedSlot::StubId)
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ScResolvePlaylistDto {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub tracks: Vec<ScPlaylistTrackSlotDto>,
}

/// Priority tiers mandated by architecture section 10.4 (`1` is highest priority):
/// 1. HLS AAC-LC -> 2. HLS MP3 -> 3. Progressive MP3 -> 4. HLS Opus
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TranscodingTier {
    HlsAac = 1,
    HlsMp3 = 2,
    ProgressiveMp3 = 3,
    HlsOpus = 4,
}

/// Selected playable SoundCloud transcoding candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedTranscoding {
    /// API endpoint URL that resolves to the signed CDN URL/manifest (`?client_id=...`).
    pub api_url: String,
    /// Priority tier selected.
    pub tier: TranscodingTier,
    /// Whether this transcoding uses HLS (`true`) or HTTP Range progressive (`false`).
    pub is_hls: bool,
    /// Target audio codec.
    pub codec: AudioCodec,
    /// Expected container hint (`Mp4` for fMP4 AAC, `Mp3`, `Ogg` for Opus).
    pub container: ContainerHint,
    /// Estimated nominal bitrate in kbps.
    pub bitrate_kbps: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateClassification {
    Supported {
        tier: TranscodingTier,
        is_hls: bool,
        codec: AudioCodec,
        container: ContainerHint,
    },
    DrmEncrypted,
    Unsupported,
}

fn classify_transcoding_format(format: &ScTranscodingFormatDto) -> CandidateClassification {
    let proto = format.protocol.trim().to_ascii_lowercase();
    let mime = format.mime_type.trim().to_ascii_lowercase();

    if proto.contains("encrypted") {
        return CandidateClassification::DrmEncrypted;
    }

    // Explicitly reject HE-AAC profiles (`mp4a.40.5`, `mp4a.40.29`) per architecture section 3 & 10.3.
    if mime.contains("mp4a.40.5") || mime.contains("mp4a.40.29") || mime.contains("he-aac") {
        return CandidateClassification::Unsupported;
    }

    match proto.as_str() {
        "hls" => {
            if mime.contains("mp4") || mime.contains("aac") {
                let container = if mime.contains("mp4") {
                    ContainerHint::Mp4
                } else {
                    ContainerHint::Adts
                };
                CandidateClassification::Supported {
                    tier: TranscodingTier::HlsAac,
                    is_hls: true,
                    codec: AudioCodec::AacLc,
                    container,
                }
            } else if mime.contains("mpeg") || mime.contains("mp3") {
                CandidateClassification::Supported {
                    tier: TranscodingTier::HlsMp3,
                    is_hls: true,
                    codec: AudioCodec::Mp3,
                    container: ContainerHint::Mp3,
                }
            } else if mime.contains("opus") || mime.contains("ogg") {
                CandidateClassification::Supported {
                    tier: TranscodingTier::HlsOpus,
                    is_hls: true,
                    codec: AudioCodec::Opus,
                    container: ContainerHint::Ogg,
                }
            } else {
                CandidateClassification::Unsupported
            }
        }
        "progressive" => {
            if mime.contains("mpeg") || mime.contains("mp3") {
                CandidateClassification::Supported {
                    tier: TranscodingTier::ProgressiveMp3,
                    is_hls: false,
                    codec: AudioCodec::Mp3,
                    container: ContainerHint::Mp3,
                }
            } else {
                CandidateClassification::Unsupported
            }
        }
        _ => CandidateClassification::Unsupported,
    }
}

fn infer_bitrate_kbps(
    preset: Option<&str>,
    quality: Option<&str>,
    codec: AudioCodec,
) -> Option<u32> {
    if let Some(p) = preset {
        let lower = p.to_ascii_lowercase();
        if lower.contains("256") {
            return Some(256);
        }
        if lower.contains("160") {
            return Some(160);
        }
        if lower.contains("128") {
            return Some(128);
        }
        if lower.contains("96") {
            return Some(96);
        }
        if lower.contains("64") {
            return Some(64);
        }
    }

    if quality.is_some_and(|q| q.eq_ignore_ascii_case("hq")) {
        return Some(256);
    }

    match codec {
        AudioCodec::AacLc => Some(160),
        AudioCodec::Mp3 => Some(128),
        AudioCodec::Opus => Some(64),
        AudioCodec::Flac | AudioCodec::Vorbis => None,
    }
}

/// Evaluates a track's policy & transcoding list to determine catalog [`TrackAvailability`].
pub(crate) fn evaluate_sc_availability(
    policy: Option<&str>,
    streamable: Option<bool>,
    transcodings: &[ScTranscodingDto],
) -> TrackAvailability {
    if let Some(pol) = policy {
        if pol.eq_ignore_ascii_case("BLOCK") {
            return TrackAvailability::Unavailable(UnavailableReason::Region);
        }
        if pol.eq_ignore_ascii_case("SNIP") {
            return TrackAvailability::Unavailable(UnavailableReason::PreviewOnly);
        }
    }

    if streamable == Some(false) {
        return TrackAvailability::Unavailable(UnavailableReason::Removed);
    }

    if transcodings.is_empty() {
        return TrackAvailability::Unavailable(UnavailableReason::Removed);
    }

    let mut saw_full_supported = false;
    let mut saw_preview_supported = false;
    let mut saw_drm = false;

    for t in transcodings {
        if t.url.trim().is_empty() {
            continue;
        }
        match classify_transcoding_format(&t.format) {
            CandidateClassification::Supported { .. } => {
                if t.snipped || t.url.contains("/preview/") {
                    saw_preview_supported = true;
                } else {
                    saw_full_supported = true;
                }
            }
            CandidateClassification::DrmEncrypted => {
                saw_drm = true;
            }
            CandidateClassification::Unsupported => {}
        }
    }

    if saw_full_supported {
        TrackAvailability::Available
    } else if saw_preview_supported {
        TrackAvailability::Unavailable(UnavailableReason::PreviewOnly)
    } else if saw_drm {
        TrackAvailability::Unavailable(UnavailableReason::DrmProtected)
    } else {
        TrackAvailability::Unavailable(UnavailableReason::Removed)
    }
}

/// Returns all supported SoundCloud transcodings ranked by architecture section 10.4 priority:
/// `HLS AAC -> HLS MP3 -> progressive MP3 -> HLS Opus`, rejecting DRM and 30s previews.
pub(crate) fn rank_supported_transcodings(
    policy: Option<&str>,
    streamable: Option<bool>,
    transcodings: &[ScTranscodingDto],
    quality_pref: QualityPreference,
) -> Result<Vec<SelectedTranscoding>, UnavailableReason> {
    if let TrackAvailability::Unavailable(reason) =
        evaluate_sc_availability(policy, streamable, transcodings)
    {
        return Err(reason);
    }

    let mut candidates: Vec<SelectedTranscoding> = transcodings
        .iter()
        .filter(|t| !t.snipped && !t.url.trim().is_empty() && !t.url.contains("/preview/"))
        .filter_map(|t| match classify_transcoding_format(&t.format) {
            CandidateClassification::Supported {
                tier,
                is_hls,
                codec,
                container,
            } => Some(SelectedTranscoding {
                api_url: t.url.clone(),
                tier,
                is_hls,
                codec,
                container,
                bitrate_kbps: infer_bitrate_kbps(t.preset.as_deref(), t.quality.as_deref(), codec),
            }),
            CandidateClassification::DrmEncrypted | CandidateClassification::Unsupported => None,
        })
        .collect();

    if candidates.is_empty() {
        return Err(UnavailableReason::Removed);
    }

    candidates.sort_by(|a, b| {
        a.tier.cmp(&b.tier).then_with(|| match quality_pref {
            QualityPreference::Economy => {
                let a_br = a.bitrate_kbps.unwrap_or(128);
                let b_br = b.bitrate_kbps.unwrap_or(128);
                let a_over = a_br > 160;
                let b_over = b_br > 160;
                a_over.cmp(&b_over).then_with(|| a_br.cmp(&b_br))
            }
            QualityPreference::Lossless | QualityPreference::High => b
                .bitrate_kbps
                .unwrap_or(0)
                .cmp(&a.bitrate_kbps.unwrap_or(0)),
        })
    });

    Ok(candidates)
}

/// Selects the optimal SoundCloud transcoding according to architecture section 10.4:
/// `HLS AAC -> HLS MP3 -> progressive MP3 -> HLS Opus`, rejecting DRM and 30s previews.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn select_best_transcoding(
    policy: Option<&str>,
    streamable: Option<bool>,
    transcodings: &[ScTranscodingDto],
    quality_pref: QualityPreference,
) -> Result<SelectedTranscoding, UnavailableReason> {
    rank_supported_transcodings(policy, streamable, transcodings, quality_pref)?
        .into_iter()
        .next()
        .ok_or(UnavailableReason::Removed)
}

impl ScTrackDto {
    pub fn into_unified_track(self) -> Option<UnifiedTrack> {
        let native_id = self.id?.into_non_empty_string()?;
        let uri = TrackUri::soundcloud(native_id).ok()?;

        let raw_title = self.title.unwrap_or_else(|| "Untitled".to_owned());
        let uploader = self.user.unwrap_or_default();
        let uploader_id = uploader.id.and_then(ScFlexId::into_non_empty_string);
        let uploader_name = uploader
            .username
            .or(uploader.full_name)
            .unwrap_or_else(|| "Unknown Artist".to_owned());
        let uploader_avatar = uploader.avatar_url;

        let pub_meta = self.publisher_metadata.unwrap_or_default();
        let cleaned = clean_soundcloud_metadata(
            &raw_title,
            &uploader_name,
            uploader_id.as_deref(),
            uploader_avatar.as_deref(),
            pub_meta.artist.as_deref(),
        );

        let artwork_url = self
            .artwork_url
            .or(uploader_avatar)
            .filter(|u| !u.trim().is_empty())
            .map(|u| upgrade_soundcloud_artwork_url(&u));

        let album = pub_meta
            .album_title
            .filter(|t| !t.trim().is_empty())
            .map(|alb_title| Album {
                id: None,
                title: alb_title,
                year: None,
                artwork_url: artwork_url.clone(),
            });

        let transcodings = self.media.map(|m| m.transcodings).unwrap_or_default();
        let availability =
            evaluate_sc_availability(self.policy.as_deref(), self.streamable, &transcodings);

        let duration_ms = self.full_duration.or(self.duration).unwrap_or(0);
        let popularity = self.playback_count.or(self.likes_count);

        Some(UnifiedTrack {
            uri,
            title: cleaned.title,
            artists: cleaned.artists,
            album,
            duration_ms,
            artwork_url,
            isrc: pub_meta.isrc.filter(|s| !s.trim().is_empty()),
            explicit: pub_meta.explicit.unwrap_or(false),
            popularity,
            availability,
            loudness: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tc(protocol: &str, mime_type: &str, preset: &str, snipped: bool) -> ScTranscodingDto {
        ScTranscodingDto {
            url: format!("https://api-v2.soundcloud.com/media/{preset}"),
            preset: Some(preset.to_owned()),
            snipped,
            format: ScTranscodingFormatDto {
                protocol: protocol.to_owned(),
                mime_type: mime_type.to_owned(),
            },
            quality: Some("sq".to_owned()),
        }
    }

    #[test]
    fn enforces_strict_priority_order_hls_aac_then_hls_mp3_then_progressive_then_opus() {
        let all_four = vec![
            make_tc("hls", "audio/ogg; codecs=\"opus\"", "opus_0_0", false),
            make_tc("progressive", "audio/mpeg", "mp3_0_0", false),
            make_tc("hls", "audio/mpeg", "mp3_1_0", false),
            make_tc("hls", "audio/mp4; codecs=\"mp4a.40.2\"", "aac_160k", false),
        ];

        let sel1 = select_best_transcoding(
            Some("ALLOW"),
            Some(true),
            &all_four,
            QualityPreference::Lossless,
        )
        .unwrap();
        assert_eq!(sel1.tier, TranscodingTier::HlsAac);
        assert_eq!(sel1.codec, AudioCodec::AacLc);
        assert_eq!(sel1.container, ContainerHint::Mp4);

        let without_aac = vec![
            make_tc("hls", "audio/ogg; codecs=\"opus\"", "opus_0_0", false),
            make_tc("progressive", "audio/mpeg", "mp3_0_0", false),
            make_tc("hls", "audio/mpeg", "mp3_1_0", false),
        ];
        let sel2 = select_best_transcoding(
            Some("ALLOW"),
            Some(true),
            &without_aac,
            QualityPreference::High,
        )
        .unwrap();
        assert_eq!(sel2.tier, TranscodingTier::HlsMp3);

        let without_hls_mp3 = vec![
            make_tc("hls", "audio/ogg; codecs=\"opus\"", "opus_0_0", false),
            make_tc("progressive", "audio/mpeg", "mp3_0_0", false),
        ];
        let sel3 = select_best_transcoding(
            Some("ALLOW"),
            Some(true),
            &without_hls_mp3,
            QualityPreference::High,
        )
        .unwrap();
        assert_eq!(sel3.tier, TranscodingTier::ProgressiveMp3);
        assert!(!sel3.is_hls);

        let only_opus = vec![make_tc(
            "hls",
            "audio/ogg; codecs=\"opus\"",
            "opus_0_0",
            false,
        )];
        let sel4 = select_best_transcoding(
            Some("ALLOW"),
            Some(true),
            &only_opus,
            QualityPreference::High,
        )
        .unwrap();
        assert_eq!(sel4.tier, TranscodingTier::HlsOpus);
        assert_eq!(sel4.codec, AudioCodec::Opus);
    }

    #[test]
    fn classifies_drm_preview_and_region_blocks_into_unavailable_reason() {
        let drm_only = vec![make_tc(
            "ctr-encrypted-hls",
            "audio/mp4; codecs=\"mp4a.40.2\"",
            "aac_256k",
            false,
        )];
        assert_eq!(
            select_best_transcoding(
                Some("ALLOW"),
                Some(true),
                &drm_only,
                QualityPreference::Lossless
            ),
            Err(UnavailableReason::DrmProtected)
        );

        let preview_only = vec![make_tc("hls", "audio/mpeg", "mp3_1_0", true)];
        assert_eq!(
            select_best_transcoding(
                Some("SNIP"),
                Some(true),
                &preview_only,
                QualityPreference::High
            ),
            Err(UnavailableReason::PreviewOnly)
        );

        assert_eq!(
            select_best_transcoding(
                Some("BLOCK"),
                Some(true),
                &preview_only,
                QualityPreference::High
            ),
            Err(UnavailableReason::Region)
        );
    }
}
