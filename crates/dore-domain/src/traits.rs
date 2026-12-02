//! Provider capability traits decoupling `dore-core` and `dore-search` from concrete APIs.

use async_trait::async_trait;

use crate::error::ProviderError;
use crate::models::{
    AccountInfo, ImportedPlaylist, LikedSyncSnapshot, PlaylistDiff, QualityPreference,
    RemotePlaylistFull, RemotePlaylistSummary, UnifiedTrack,
};
use crate::secret::SecretToken;
use crate::stream::ResolvedStream;
use crate::uri::ProviderKind;
use crate::wave::{WaveBatch, WaveFeedbackEvent, WaveSeed, WaveSession, WaveSettings};

/// Base trait implemented by every music catalog & stream source (Yandex Music, SoundCloud).
#[async_trait]
pub trait MusicProvider: Send + Sync {
    /// Identifies which provider implementation this instance represents.
    fn kind(&self) -> ProviderKind;

    /// Searches catalog tracks matching `query` (up to `limit` items).
    async fn search_tracks(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<UnifiedTrack>, ProviderError>;

    /// Fetches track metadata in batch by provider-native IDs (e.g. Yandex `POST /tracks`).
    async fn get_tracks(&self, native_ids: &[String]) -> Result<Vec<UnifiedTrack>, ProviderError>;

    /// Lazily resolves a playable stream URL/manifest for `native_id` according to `quality`.
    async fn resolve_stream(
        &self,
        native_id: &str,
        quality: QualityPreference,
    ) -> Result<ResolvedStream, ProviderError>;
}

/// Account authentication lifecycle (implemented by Yandex Music).
#[async_trait]
pub trait AuthProvider: Send + Sync {
    /// Validates the currently configured token and fetches account status (`uid`, `login`, `has_plus`).
    async fn validate_token(&self) -> Result<AccountInfo, ProviderError>;

    /// Sets a new OAuth/manual token, validates it against the server, and returns [`AccountInfo`].
    async fn set_token(&self, token: SecretToken) -> Result<AccountInfo, ProviderError>;

    /// Clears in-memory credentials for this provider.
    async fn logout(&self) -> Result<(), ProviderError>;
}

/// Cloud-synced user library operations (liked tracks and user playlists in Yandex Music).
#[async_trait]
pub trait UserLibraryProvider: Send + Sync {
    /// Polls user's liked tracks, returning [`LikedSyncSnapshot::Unchanged`] if `since_revision` matches.
    async fn fetch_liked_tracks(
        &self,
        since_revision: Option<u64>,
    ) -> Result<LikedSyncSnapshot, ProviderError>;

    /// Adds (`liked = true`) or removes (`liked = false`) tracks in batch, returning the new server revision.
    async fn set_tracks_liked(
        &self,
        native_ids: &[String],
        liked: bool,
    ) -> Result<u64, ProviderError>;

    /// Lists all cloud playlists owned by the authenticated user.
    async fn fetch_user_playlists(&self) -> Result<Vec<RemotePlaylistSummary>, ProviderError>;

    /// Fetches the full track list and current revision of a specific cloud playlist.
    async fn fetch_playlist(
        &self,
        playlist_kind: &str,
    ) -> Result<RemotePlaylistFull, ProviderError>;

    /// Applies a relative diff against `base_revision` and returns the **new** revision confirmed by the server.
    async fn change_playlist(
        &self,
        playlist_kind: &str,
        base_revision: u64,
        diff: PlaylistDiff,
    ) -> Result<u64, ProviderError>;
}

/// Personalized endless radio wave ("Моя волна" via Yandex Rotor API).
#[async_trait]
pub trait RadioWaveProvider: Send + Sync {
    /// Starts a new wave session seeded by `seeds` and `settings`, returning the session and initial batch.
    async fn start_wave(
        &self,
        seeds: &[WaveSeed],
        settings: &WaveSettings,
    ) -> Result<WaveSession, ProviderError>;

    /// Requests the next batch of wave tracks, passing `recent_queue` track IDs to prevent repeats.
    async fn next_batch(
        &self,
        session: &WaveSession,
        recent_queue: &[String],
    ) -> Result<WaveBatch, ProviderError>;

    /// Sends an asynchronous playback/skip/like feedback event for the given wave session.
    async fn send_feedback(
        &self,
        session: &WaveSession,
        event: WaveFeedbackEvent,
    ) -> Result<(), ProviderError>;
}

/// Imports a public/shared playlist by URL from a provider.
#[async_trait]
pub trait PlaylistImportProvider: Send + Sync {
    /// Parses `url`, fetches the remote playlist, and hydrates all tracks in order.
    async fn fetch_playlist_by_url(&self, url: &str) -> Result<ImportedPlaylist, ProviderError>;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Compile-time verification that all 4 provider traits remain `dyn`-compatible (`Arc<dyn Trait>`),
    /// enabling `dore-core` and `dore-search` to hold trait objects and mock providers in tests.
    #[test]
    fn traits_are_dyn_compatible() {
        fn _assert_object_safe(
            _music: Option<Arc<dyn MusicProvider>>,
            _auth: Option<Arc<dyn AuthProvider>>,
            _library: Option<Arc<dyn UserLibraryProvider>>,
            _wave: Option<Arc<dyn RadioWaveProvider>>,
        ) {
        }

        _assert_object_safe(None, None, None, None);
    }
}
