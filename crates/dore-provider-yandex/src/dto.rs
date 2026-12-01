//! Tolerant (`#[serde(default)]`) DTOs for unofficial Yandex Music JSON/XML responses.
//!
//! Unknown fields are ignored and numeric/string ID polymorphism (`FlexId`) is handled
//! transparently so minor upstream schema variations never panic or break whole screens.

use chrono::{DateTime, Utc};
use dore_domain::{
    AccountInfo, Album, Artist, AudioCodec, ContainerHint, LikedTrackEntry, Loudness,
    ProviderError, ProviderKind, RemotePlaylistSummary, TrackAvailability, TrackUri,
    UnavailableReason, UnifiedTrack, WaveBatch, WaveTrackItem,
};
use serde::Deserialize;

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// Flexible identifier accepting JSON strings, signed integers, or unsigned integers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(untagged)]
pub enum FlexId {
    String(String),
    Uint(u64),
    Int(i64),
}

impl Default for FlexId {
    fn default() -> Self {
        Self::String(String::new())
    }
}

impl FlexId {
    #[must_use]
    pub fn into_string(self) -> String {
        match self {
            Self::String(s) => s,
            Self::Uint(n) => n.to_string(),
            Self::Int(n) => n.to_string(),
        }
    }

    #[must_use]
    pub fn as_non_empty_string(&self) -> Option<String> {
        let s = self.clone().into_string();
        if s.trim().is_empty() { None } else { Some(s) }
    }
}

/// Top-level Yandex Music API response envelope (`{"invocationInfo": ..., "result": ..., "error": ...}`).
#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: serde::de::DeserializeOwned"))]
pub(crate) struct YmEnvelope<T> {
    #[serde(default)]
    pub result: Option<T>,
    #[serde(default)]
    pub error: Option<YmApiErrorDto>,
}

impl<T: serde::de::DeserializeOwned> YmEnvelope<T> {
    pub fn into_result(self, context: &str) -> Result<T, ProviderError> {
        if let Some(err) = self.error {
            return Err(err.into_provider_error());
        }
        self.result.ok_or_else(|| {
            ProviderError::ApiChanged(format!("отсутствует поле result в ответе {context}"))
        })
    }
}

/// Error object inside a Yandex Music JSON response (`{"name": "wrong-revision", "message": "..."}`).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct YmApiErrorDto {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub message: Option<String>,
}

impl YmApiErrorDto {
    pub fn into_provider_error(self) -> ProviderError {
        let name_lower = self.name.to_ascii_lowercase();
        let msg_lower = self
            .message
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();

        if name_lower.contains("wrong-revision")
            || name_lower.contains("revision")
            || msg_lower.contains("wrong-revision")
        {
            return ProviderError::RevisionConflict {
                server_revision: None,
            };
        }
        if name_lower.contains("unauthorized") || name_lower.contains("session-expired") {
            return ProviderError::Unauthorized;
        }
        if name_lower.contains("not-found") {
            return ProviderError::NotFound;
        }

        let detail = match self.message {
            Some(m) if !m.is_empty() => format!("{}: {m}", self.name),
            _ => self.name,
        };
        ProviderError::ApiChanged(detail)
    }
}

// ---------------------------------------------------------------------------
// Account Status (`/account/status`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmAccountStatusResultDto {
    #[serde(default)]
    pub account: YmAccountDto,
    #[serde(default)]
    pub plus: Option<YmPlusDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmAccountDto {
    #[serde(default)]
    pub uid: Option<FlexId>,
    #[serde(default)]
    pub login: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub full_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmPlusDto {
    #[serde(default)]
    pub has_plus: bool,
}

impl YmAccountStatusResultDto {
    pub fn into_account_info(self) -> Result<AccountInfo, ProviderError> {
        let uid = self
            .account
            .uid
            .and_then(|id| id.as_non_empty_string())
            .ok_or_else(|| ProviderError::ApiChanged("отсутствует account.uid".to_owned()))?;
        let login = self.account.login.unwrap_or_else(|| uid.clone());
        let display_name = self.account.display_name.or(self.account.full_name);
        let has_plus = self.plus.is_some_and(|p| p.has_plus);

        Ok(AccountInfo {
            provider: ProviderKind::Yandex,
            uid,
            login,
            display_name,
            avatar_url: None,
            has_plus,
        })
    }
}

// ---------------------------------------------------------------------------
// Catalog Track, Artist, Album, Loudness (`r128`), Search
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub(crate) struct YmR128Dto {
    /// Integrated loudness in LUFS (`r128.i`).
    #[serde(default)]
    pub i: Option<f32>,
    /// True peak in dBTP (`r128.tp`).
    #[serde(default)]
    pub tp: Option<f32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmArtistDto {
    #[serde(default)]
    pub id: Option<FlexId>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cover: Option<YmCoverDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmCoverDto {
    #[serde(default)]
    pub uri: Option<String>,
    #[serde(default)]
    pub items_uri: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmAlbumDto {
    #[serde(default)]
    pub id: Option<FlexId>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub year: Option<u16>,
    #[serde(default)]
    pub cover_uri: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmTrackDto {
    #[serde(default)]
    pub id: Option<FlexId>,
    #[serde(default)]
    pub real_id: Option<FlexId>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub available: Option<bool>,
    #[serde(default)]
    pub available_for_premium_users: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub disclaimers: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub cover_uri: Option<String>,
    #[serde(default)]
    pub og_image: Option<String>,
    #[serde(default)]
    pub content_warning: Option<String>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub r128: Option<YmR128Dto>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub artists: Vec<YmArtistDto>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub albums: Vec<YmAlbumDto>,
}

impl YmTrackDto {
    pub fn into_unified_track(self, artwork_size: &str) -> Option<UnifiedTrack> {
        let native_id = self
            .id
            .and_then(|v| v.as_non_empty_string())
            .or_else(|| self.real_id.and_then(|v| v.as_non_empty_string()))?;

        let uri = TrackUri::yandex(native_id).ok()?;

        let base_title = self.title.unwrap_or_else(|| "Без названия".to_owned());
        let title = match self.version {
            Some(ver) if !ver.trim().is_empty() => format!("{base_title} ({ver})"),
            _ => base_title,
        };

        let artists: Vec<Artist> = self
            .artists
            .into_iter()
            .filter_map(|a| {
                let name = a.name?.trim().to_owned();
                if name.is_empty() {
                    return None;
                }
                let avatar_url = a
                    .cover
                    .and_then(|c| c.uri.or_else(|| c.items_uri.into_iter().next()))
                    .map(|raw| normalize_yandex_image_uri(&raw, artwork_size));
                Some(Artist {
                    id: a.id.and_then(|id| id.as_non_empty_string()),
                    name,
                    avatar_url,
                })
            })
            .collect();

        let first_album = self.albums.into_iter().next();
        let album_cover = first_album
            .as_ref()
            .and_then(|alb| alb.cover_uri.as_deref())
            .map(|raw| normalize_yandex_image_uri(raw, artwork_size));

        let album = first_album.and_then(|alb| {
            let alb_title = alb.title?;
            Some(Album {
                id: alb.id.and_then(|id| id.as_non_empty_string()),
                title: alb_title,
                year: alb.year,
                artwork_url: alb
                    .cover_uri
                    .as_deref()
                    .map(|raw| normalize_yandex_image_uri(raw, artwork_size)),
            })
        });

        let artwork_url = self
            .cover_uri
            .as_deref()
            .or(self.og_image.as_deref())
            .map(|raw| normalize_yandex_image_uri(raw, artwork_size))
            .or(album_cover);

        let availability = classify_track_availability(
            self.available,
            self.available_for_premium_users,
            &self.disclaimers,
            self.error.as_deref(),
        );

        let loudness = self.r128.and_then(|r| {
            r.i.filter(|val| val.is_finite())
                .map(|integrated_lufs| Loudness {
                    integrated_lufs,
                    true_peak_db: r.tp.filter(|tp| tp.is_finite()),
                })
        });

        let explicit = self
            .content_warning
            .as_deref()
            .is_some_and(|w| w.eq_ignore_ascii_case("explicit"));

        Some(UnifiedTrack {
            uri,
            title,
            artists,
            album,
            duration_ms: self.duration_ms.unwrap_or(0),
            artwork_url,
            isrc: self.isrc.filter(|s| !s.trim().is_empty()),
            explicit,
            popularity: None,
            availability,
            loudness,
        })
    }
}

fn classify_track_availability(
    available: Option<bool>,
    available_for_premium: Option<bool>,
    disclaimers: &[String],
    error: Option<&str>,
) -> TrackAvailability {
    if available == Some(true) {
        return TrackAvailability::Available;
    }

    if let Some(err) = error {
        let lower = err.to_ascii_lowercase();
        if lower.contains("not-found") || lower.contains("removed") || lower.contains("no-rights") {
            return TrackAvailability::Unavailable(UnavailableReason::Removed);
        }
        if lower.contains("geo") || lower.contains("region") {
            return TrackAvailability::Unavailable(UnavailableReason::Region);
        }
    }

    if disclaimers
        .iter()
        .any(|d| d.to_ascii_lowercase().contains("region"))
    {
        return TrackAvailability::Unavailable(UnavailableReason::Region);
    }

    if available == Some(false) {
        if available_for_premium == Some(true) {
            return TrackAvailability::Unavailable(UnavailableReason::SubscriptionRequired);
        }
        return TrackAvailability::Unavailable(UnavailableReason::Removed);
    }

    TrackAvailability::Available
}

/// Normalizes a Yandex image URI template (`avatars.yandex.net/.../%%`) into a full `https://` URL.
#[must_use]
pub fn normalize_yandex_image_uri(raw: &str, size: &str) -> String {
    let sized = if raw.contains("%%") {
        raw.replace("%%", size)
    } else {
        raw.to_owned()
    };

    if sized.starts_with("https://") || sized.starts_with("http://") {
        sized
    } else {
        let trimmed = sized.trim_start_matches('/');
        format!("https://{trimmed}")
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct YmSearchResultDto {
    #[serde(default)]
    pub tracks: Option<YmSearchTracksBlockDto>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct YmSearchTracksBlockDto {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub results: Vec<YmTrackDto>,
}

// ---------------------------------------------------------------------------
// Stream Resolution (`/get-file-info` & `/tracks/{id}/download-info`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmGetFileInfoResultDto {
    #[serde(default)]
    pub download_info: Option<YmGetFileInfoDownloadDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmGetFileInfoDownloadDto {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub urls: Vec<String>,
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub bitrate: Option<u32>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
}

/// Maps a Yandex codec identifier (`flac`, `flac-mp4`, `aac`, `aac-mp4`, `mp3`) to [`AudioCodec`] + [`ContainerHint`].
/// Explicitly rejects `he-aac` variants (`he-aac`, `he-aac-mp4`) because `symphonia` only decodes AAC-LC.
pub(crate) fn map_yandex_codec(raw_codec: &str) -> Option<(AudioCodec, ContainerHint)> {
    match raw_codec.trim().to_ascii_lowercase().as_str() {
        "flac" => Some((AudioCodec::Flac, ContainerHint::Flac)),
        "flac-mp4" => Some((AudioCodec::Flac, ContainerHint::Mp4)),
        "aac" => Some((AudioCodec::AacLc, ContainerHint::Adts)),
        "aac-mp4" => Some((AudioCodec::AacLc, ContainerHint::Mp4)),
        "mp3" => Some((AudioCodec::Mp3, ContainerHint::Mp3)),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmDownloadInfoEntryDto {
    #[serde(default)]
    pub codec: String,
    #[serde(default)]
    pub bitrate_in_kbps: u32,
    #[serde(default)]
    pub preview: bool,
    #[serde(default)]
    pub download_info_url: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct YmDirectDownloadSpecDto {
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub ts: String,
    #[serde(default)]
    pub s: String,
}

impl YmDirectDownloadSpecDto {
    /// Parses `<download-info><host>...</host><path>...</path><ts>...</ts><s>...</s></download-info>` XML
    /// as a fallback if the storage endpoint ignores `format=json`.
    pub fn from_xml(xml: &str) -> Option<Self> {
        Some(Self {
            host: extract_xml_tag(xml, "host")?,
            path: extract_xml_tag(xml, "path")?,
            ts: extract_xml_tag(xml, "ts")?,
            s: extract_xml_tag(xml, "s")?,
        })
    }

    pub fn is_complete(&self) -> bool {
        !self.host.is_empty() && !self.path.is_empty() && !self.ts.is_empty() && !self.s.is_empty()
    }
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let (_, after_open) = xml.split_once(&open)?;
    let (value, _) = after_open.split_once(&close)?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Likes & Cloud Playlists
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub(crate) struct YmLikesWrapperDto {
    #[serde(default)]
    pub library: Option<YmLikesLibraryDto>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct YmLikesLibraryDto {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub tracks: Vec<YmLikedShortTrackDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmLikedShortTrackDto {
    #[serde(default)]
    pub id: Option<FlexId>,
    #[serde(default)]
    pub album_id: Option<FlexId>,
    #[serde(default)]
    pub timestamp: Option<DateTime<Utc>>,
}

impl YmLikedShortTrackDto {
    pub fn into_entry(self) -> Option<LikedTrackEntry> {
        let native_id = self.id.and_then(|id| id.as_non_empty_string())?;
        Some(LikedTrackEntry {
            native_id,
            album_id: self.album_id.and_then(|aid| aid.as_non_empty_string()),
            liked_at: self.timestamp,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct YmRevisionOnlyDto {
    #[serde(default)]
    pub revision: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmPlaylistDto {
    #[serde(default)]
    pub kind: Option<FlexId>,
    #[serde(default)]
    pub uid: Option<FlexId>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub track_count: Option<usize>,
    #[serde(default)]
    pub revision: Option<u64>,
    #[serde(default)]
    pub og_image: Option<String>,
    #[serde(default)]
    pub cover: Option<YmCoverDto>,
    #[serde(default)]
    pub modified: Option<DateTime<Utc>>,
    #[serde(default)]
    pub tracks: Vec<YmPlaylistTrackSlotDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmPlaylistTrackSlotDto {
    #[serde(default)]
    pub id: Option<FlexId>,
    #[serde(default)]
    pub album_id: Option<FlexId>,
    #[serde(default)]
    pub track: Option<YmTrackDto>,
}

impl YmPlaylistDto {
    pub fn to_summary(&self, artwork_size: &str) -> Option<RemotePlaylistSummary> {
        let playlist_kind = self.kind.as_ref()?.as_non_empty_string()?;
        let owner_uid = self
            .uid
            .as_ref()
            .and_then(FlexId::as_non_empty_string)
            .unwrap_or_default();
        let cover_url = self
            .cover
            .as_ref()
            .and_then(|c| {
                c.uri
                    .as_deref()
                    .or_else(|| c.items_uri.first().map(String::as_str))
            })
            .or(self.og_image.as_deref())
            .map(|raw| normalize_yandex_image_uri(raw, artwork_size));

        let track_count = self.track_count.unwrap_or(self.tracks.len());

        Some(RemotePlaylistSummary {
            playlist_kind,
            owner_uid,
            title: self
                .title
                .clone()
                .unwrap_or_else(|| "Без названия".to_owned()),
            description: self.description.clone().filter(|s| !s.trim().is_empty()),
            track_count,
            revision: self.revision.unwrap_or(1),
            cover_url,
            updated_at: self.modified,
        })
    }
}

// ---------------------------------------------------------------------------
// Rotor ("Моя волна") Session & Station DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmRotorSessionResultDto {
    #[serde(default)]
    pub radio_session_id: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub sequence: Vec<YmRotorSequenceItemDto>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct YmRotorTracksResultDto {
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub sequence: Vec<YmRotorSequenceItemDto>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct YmRotorSequenceItemDto {
    #[serde(default)]
    pub track: Option<YmTrackDto>,
    #[serde(default)]
    pub liked: bool,
}

pub(crate) fn sequence_into_wave_batch(
    batch_id: Option<String>,
    sequence: Vec<YmRotorSequenceItemDto>,
    artwork_size: &str,
) -> WaveBatch {
    let tracks = sequence
        .into_iter()
        .filter_map(|slot| {
            let unified = slot.track?.into_unified_track(artwork_size)?;
            Some(WaveTrackItem {
                track: unified,
                liked: slot.liked,
            })
        })
        .collect();

    WaveBatch {
        batch_id: batch_id.unwrap_or_default(),
        tracks,
    }
}
