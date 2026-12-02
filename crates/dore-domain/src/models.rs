//! Core catalog, account, preference, likes, and playlist domain models.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::UnavailableReason;
use crate::uri::{ProviderKind, TrackUri};

/// Performer / uploader credit on a track or album.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Artist {
    /// Provider-native artist identifier, if available (optional for parsed SoundCloud credits).
    #[serde(default)]
    pub id: Option<String>,
    /// Display name of the artist.
    pub name: String,
    /// Optional square artist avatar URL.
    #[serde(default)]
    pub avatar_url: Option<String>,
}

impl Artist {
    /// Creates an [`Artist`] with only a display name.
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            id: None,
            name: name.into(),
            avatar_url: None,
        }
    }
}

/// Release / album metadata associated with a track.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Album {
    /// Provider-native album identifier, if available.
    #[serde(default)]
    pub id: Option<String>,
    /// Album title.
    pub title: String,
    /// Release year, if known.
    #[serde(default)]
    pub year: Option<u16>,
    /// Optional cover artwork URL.
    #[serde(default)]
    pub artwork_url: Option<String>,
}

/// Integrated loudness metadata (e.g. EBU R128 LUFS from Yandex Music or local analysis).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Loudness {
    /// Integrated loudness in LUFS (typically negative, e.g. `-14.0`).
    pub integrated_lufs: f32,
    /// Optional true-peak value in dBTP.
    #[serde(default)]
    pub true_peak_db: Option<f32>,
}

/// Playability state of a catalog track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackAvailability {
    /// Full track is available for playback.
    #[default]
    Available,
    /// Track is restricted or degraded for a known reason.
    Unavailable(UnavailableReason),
}

impl TrackAvailability {
    /// Returns `true` when the full track can be played without restrictions.
    #[must_use]
    pub const fn is_full_track(self) -> bool {
        matches!(self, Self::Available)
    }

    /// Database slug matching architecture section 13 (`ok | preview | drm | region | removed | subscription`).
    #[must_use]
    pub const fn as_db_slug(self) -> &'static str {
        match self {
            Self::Available => "ok",
            Self::Unavailable(reason) => reason.as_slug(),
        }
    }
}

/// Provider-agnostic track metadata used across search, queue, library, and UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedTrack {
    /// Canonical lazy-resolved track URI (`dore://yandex/...`, `dore://soundcloud/...`).
    pub uri: TrackUri,
    /// Normalized or provider track title.
    pub title: String,
    /// Ordered list of credited artists.
    #[serde(default)]
    pub artists: Vec<Artist>,
    /// Optional album metadata.
    #[serde(default)]
    pub album: Option<Album>,
    /// Track duration in milliseconds.
    pub duration_ms: u64,
    /// Cover artwork URL, if available.
    #[serde(default)]
    pub artwork_url: Option<String>,
    /// International Standard Recording Code (used for exact cross-provider deduplication).
    #[serde(default)]
    pub isrc: Option<String>,
    /// Whether the track carries an explicit content advisory.
    #[serde(default)]
    pub explicit: bool,
    /// Optional provider popularity metric (e.g. playback or likes count) for search tie-breaking.
    #[serde(default)]
    pub popularity: Option<u64>,
    /// Availability status (full track vs preview/DRM/region-locked).
    #[serde(default)]
    pub availability: TrackAvailability,
    /// Loudness metadata for volume normalization, if known.
    #[serde(default)]
    pub loudness: Option<Loudness>,
}

impl UnifiedTrack {
    /// Source provider derived from `self.uri`.
    #[must_use]
    pub const fn provider(&self) -> ProviderKind {
        self.uri.provider()
    }

    /// Provider-native ID derived from `self.uri`.
    #[must_use]
    pub fn native_id(&self) -> &str {
        self.uri.native_id()
    }

    /// Track duration as [`Duration`].
    #[must_use]
    pub const fn duration(&self) -> Duration {
        Duration::from_millis(self.duration_ms)
    }

    /// Comma-joined display string of artist names (or `"Unknown Artist"` when empty).
    #[must_use]
    pub fn artists_display(&self) -> String {
        if self.artists.is_empty() {
            return "Unknown Artist".to_owned();
        }
        let mut out = String::new();
        for (idx, artist) in self.artists.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            out.push_str(&artist.name);
        }
        out
    }
}

/// Authenticated user account summary (currently implemented by Yandex Music).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    /// Provider this account belongs to.
    pub provider: ProviderKind,
    /// Stable numeric/string user identifier (`uid`).
    pub uid: String,
    /// Account login handle.
    pub login: String,
    /// Optional human-readable display name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Optional profile avatar URL.
    #[serde(default)]
    pub avatar_url: Option<String>,
    /// Active Yandex Plus subscription flag (unlocks lossless FLAC).
    pub has_plus: bool,
}

/// User-selected audio quality preference (defaults to [`QualityPreference::Lossless`] per owner decision).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPreference {
    /// Prefer lossless FLAC, gracefully falling back to `High` -> `Economy`.
    #[default]
    Lossless,
    /// High-bitrate lossy (~256-320 kbps AAC-LC / MP3).
    High,
    /// Bandwidth-saving (~128-192 kbps AAC-LC / MP3).
    Economy,
}

/// Lightweight entry in a provider's liked-tracks revision snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LikedTrackEntry {
    /// Provider-native track ID.
    pub native_id: String,
    /// Optional provider album ID paired with the liked track.
    #[serde(default)]
    pub album_id: Option<String>,
    /// Timestamp when the track was liked, if reported by the server.
    #[serde(default)]
    pub liked_at: Option<DateTime<Utc>>,
}

/// Result of polling liked tracks from a cloud library provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LikedSyncSnapshot {
    /// Server revision matches `since_revision`; local cache is still current.
    Unchanged {
        /// Current server revision.
        revision: u64,
    },
    /// Server revision advanced; contains the full ordered list of liked track entries.
    Updated {
        /// New server revision.
        revision: u64,
        /// Liked tracks ordered as returned by the provider.
        entries: Vec<LikedTrackEntry>,
    },
}

/// Origin/storage kind of a playlist inside Dore (`PLAYLISTS.origin` in SQLite).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaylistOrigin {
    /// Local-first hybrid Dore playlist mixing Yandex Music and SoundCloud tracks.
    DoreHybrid,
    /// Cloud-synced Yandex Music user playlist.
    YandexCloud,
}

/// Local/unified playlist header stored in Dore's library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistSummary {
    /// Local playlist identifier (UUID for `DoreHybrid`, `"yandex:<kind>"` for `YandexCloud`).
    pub id: String,
    /// Whether this playlist is local-hybrid or synced with Yandex Cloud.
    pub origin: PlaylistOrigin,
    /// Provider `kind` for cloud playlists (`None` for local hybrid playlists).
    #[serde(default)]
    pub remote_kind: Option<String>,
    /// Last server-confirmed revision for cloud playlists.
    #[serde(default)]
    pub remote_revision: Option<u64>,
    /// Playlist title.
    pub title: String,
    /// Optional playlist description.
    #[serde(default)]
    pub description: Option<String>,
    /// Optional cover artwork URL.
    #[serde(default)]
    pub cover_url: Option<String>,
    /// Number of tracks in the playlist.
    pub track_count: usize,
    /// Last modification timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Single ordered entry inside a local/hybrid or cached [`Playlist`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaylistItem {
    /// Optional SQLite row ID (`PLAYLIST_ITEMS.id`).
    #[serde(default)]
    pub id: Option<i64>,
    /// Resolved catalog track metadata.
    pub track: UnifiedTrack,
    /// Fractional position order allowing insertions/reordering without renumbering all rows.
    pub position_order: f64,
    /// Timestamp when the item was added to the playlist.
    pub added_at: DateTime<Utc>,
}

/// Full playlist with both summary metadata and ordered items.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    /// Playlist summary metadata.
    pub summary: PlaylistSummary,
    /// Ordered playlist items.
    pub items: Vec<PlaylistItem>,
}

/// Summary of a user playlist returned by a cloud provider (`/users/{uid}/playlists/list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePlaylistSummary {
    /// Provider playlist `kind` identifier.
    pub playlist_kind: String,
    /// Owner user ID (`uid`).
    pub owner_uid: String,
    /// Playlist title.
    pub title: String,
    /// Optional description.
    #[serde(default)]
    pub description: Option<String>,
    /// Track count reported by the server.
    pub track_count: usize,
    /// Monotonically increasing server revision number.
    pub revision: u64,
    /// Optional cover artwork URL.
    #[serde(default)]
    pub cover_url: Option<String>,
    /// Optional server modification timestamp.
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

/// Full remote cloud playlist including its tracks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemotePlaylistFull {
    /// Cloud playlist header and current `revision`.
    pub summary: RemotePlaylistSummary,
    /// Ordered tracks inside the cloud playlist.
    pub tracks: Vec<UnifiedTrack>,
}

/// Public or shared playlist imported by URL from a provider (Yandex Music / SoundCloud).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportedPlaylist {
    /// Source provider that owns the playlist URL.
    pub source_provider: ProviderKind,
    /// Canonical or original playlist URL.
    pub source_url: String,
    /// Playlist title.
    pub title: String,
    /// Optional description.
    pub description: Option<String>,
    /// Optional cover artwork URL.
    pub cover_url: Option<String>,
    /// Ordered resolved tracks in the playlist.
    pub tracks: Vec<UnifiedTrack>,
}

/// Reference to a provider track inside a [`PlaylistDiff`] mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistTrackRef {
    /// Provider-native track ID.
    pub native_id: String,
    /// Optional provider album ID required by Yandex `change-relative` operations.
    #[serde(default)]
    pub album_id: Option<String>,
}

/// Atomic relative mutation operation for cloud playlist sync (`change-relative`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaylistDiffOp {
    /// Insert one or more tracks starting at index `at`.
    Insert {
        /// Zero-based insertion index.
        at: usize,
        /// Tracks to insert in order.
        tracks: Vec<PlaylistTrackRef>,
    },
    /// Delete tracks in half-open range `[from, to)`, carrying expected track IDs for conflict recomputation.
    Delete {
        /// Inclusive start index.
        from: usize,
        /// Exclusive end index.
        to: usize,
        /// Track identifiers expected at `[from, to)` (used to recompute by track ID on revision conflicts).
        tracks: Vec<PlaylistTrackRef>,
    },
}

/// Batch of relative playlist operations submitted against a `base_revision`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PlaylistDiff {
    /// Ordered list of operations to apply.
    pub operations: Vec<PlaylistDiffOp>,
}

impl PlaylistDiff {
    /// Creates a single-insert [`PlaylistDiff`].
    #[must_use]
    pub fn insert(at: usize, tracks: Vec<PlaylistTrackRef>) -> Self {
        Self {
            operations: vec![PlaylistDiffOp::Insert { at, tracks }],
        }
    }

    /// Creates a single-delete [`PlaylistDiff`].
    #[must_use]
    pub fn delete(from: usize, to: usize, tracks: Vec<PlaylistTrackRef>) -> Self {
        Self {
            operations: vec![PlaylistDiffOp::Delete { from, to, tracks }],
        }
    }

    /// Returns `true` when there are no operations in this diff.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_quality_preference_is_lossless() {
        assert_eq!(QualityPreference::default(), QualityPreference::Lossless);
    }

    #[test]
    fn unified_track_helpers_and_json_roundtrip() {
        let track = UnifiedTrack {
            uri: TrackUri::soundcloud("555123").unwrap(),
            title: "Night Drive".to_owned(),
            artists: vec![Artist::named("Kavinsky"), Artist::named("Lovefoxxx")],
            album: Some(Album {
                id: Some("alb-1".to_owned()),
                title: "OutRun".to_owned(),
                year: Some(2013),
                artwork_url: None,
            }),
            duration_ms: 258_000,
            artwork_url: Some("https://img.example/cover.jpg".to_owned()),
            isrc: Some("FRUM71201054".to_owned()),
            explicit: false,
            popularity: Some(1_200_000),
            availability: TrackAvailability::Available,
            loudness: Some(Loudness {
                integrated_lufs: -11.4,
                true_peak_db: Some(-0.2),
            }),
        };

        assert_eq!(track.provider(), ProviderKind::SoundCloud);
        assert_eq!(track.native_id(), "555123");
        assert_eq!(track.duration(), Duration::from_secs(258));
        assert_eq!(track.artists_display(), "Kavinsky, Lovefoxxx");
        assert!(track.availability.is_full_track());
        assert_eq!(track.availability.as_db_slug(), "ok");

        let encoded = serde_json::to_string(&track).unwrap();
        let decoded: UnifiedTrack = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, track);
    }
}
