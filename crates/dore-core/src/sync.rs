//! `LibrarySyncEngine`: revision-based Yandex likes/playlists sync, outbox coalescing & batching,
//! `RevisionConflict` recomputation by track ID + single retry, and `401 Unauthorized` pause without
//! losing pending local mutations (architecture section 8.2).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::Utc;
use dore_domain::{
    LikedSyncSnapshot, MusicProvider, PlaylistDiff, PlaylistTrackRef, ProviderError,
    RemotePlaylistFull, TrackUri, UnifiedTrack, UserLibraryProvider,
};
use dore_storage::{OutboxActionType, OutboxEntry, OutboxPayload, OutboxStatus, Storage};

/// Periodic background cloud library sync interval (`10 minutes`, architecture section 8.2).
pub const CLOUD_SYNC_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Batch size when fetching missing Yandex track metadata (`POST /tracks`).
const TRACK_METADATA_BATCH_SIZE: usize = 50;

/// Notification produced during a sync pass so `DoreCore` can update UI state/banners/toasts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncEvent {
    /// Local SQLite library changed (reload UI library snapshot).
    LibraryUpdated,
    /// Yandex Music returned `401 Unauthorized` (pause cloud sync, keep outbox intact).
    YandexAuthRequired,
    /// Cloud playlist sync failed after conflict retry (architecture section 8.2).
    PlaylistSyncFailed {
        /// Local playlist ID.
        playlist_id: String,
        /// User-facing error text.
        message: String,
    },
    /// Outbox entry permanently failed after 10 retries.
    OutboxFailed {
        /// User-facing error text.
        message: String,
    },
    /// Transient cloud provider degradation message.
    ProviderDegraded(String),
}

type YandexSyncProviders = (
    Option<Arc<dyn UserLibraryProvider>>,
    Option<Arc<dyn MusicProvider>>,
);

/// Coordinates bidirectional Yandex Cloud library synchronization atop local-first SQLite [`Storage`].
#[derive(Clone)]
pub struct LibrarySyncEngine {
    storage: Storage,
    yandex_library: Arc<RwLock<Option<Arc<dyn UserLibraryProvider>>>>,
    yandex_music: Arc<RwLock<Option<Arc<dyn MusicProvider>>>>,
}

impl LibrarySyncEngine {
    /// Creates a new [`LibrarySyncEngine`].
    #[must_use]
    pub fn new(
        storage: Storage,
        yandex_library: Option<Arc<dyn UserLibraryProvider>>,
        yandex_music: Option<Arc<dyn MusicProvider>>,
    ) -> Self {
        Self {
            storage,
            yandex_library: Arc::new(RwLock::new(yandex_library)),
            yandex_music: Arc::new(RwLock::new(yandex_music)),
        }
    }

    /// Replaces the Yandex provider trait objects (e.g. after proxy reconfiguration).
    pub fn replace_providers(
        &self,
        yandex_library: Option<Arc<dyn UserLibraryProvider>>,
        yandex_music: Option<Arc<dyn MusicProvider>>,
    ) {
        if let Ok(mut g) = self.yandex_library.write() {
            *g = yandex_library;
        }
        if let Ok(mut g) = self.yandex_music.write() {
            *g = yandex_music;
        }
    }

    fn providers(&self) -> YandexSyncProviders {
        let lib = self.yandex_library.read().ok().and_then(|g| g.clone());
        let music = self.yandex_music.read().ok().and_then(|g| g.clone());
        (lib, music)
    }

    /// Drains currently due `SYNC_OUTBOX` entries:
    /// - Batches `like_add` and `like_remove` into bulk Yandex API calls
    /// - Applies `playlist_add` / `playlist_remove` with `RevisionConflict` recomputation by track ID + 1 retry
    /// - On `401 Unauthorized`, returns entries back to `pending` without losing user intent!
    pub async fn process_outbox_once(&self) -> Vec<SyncEvent> {
        let (Some(lib_provider), _) = self.providers() else {
            return Vec::new();
        };

        let now = Utc::now().timestamp();
        let claimed = match self.storage.claim_due_outbox_entries(now, 64).await {
            Ok(entries) => entries,
            Err(err) => {
                tracing::error!(error = %err, "failed claiming due outbox entries");
                return Vec::new();
            }
        };

        if claimed.is_empty() {
            return Vec::new();
        }

        let mut events = Vec::new();
        let mut like_adds = Vec::new();
        let mut like_removes = Vec::new();
        let mut playlist_ops = Vec::new();

        for entry in claimed {
            match entry.action_type {
                OutboxActionType::LikeAdd => like_adds.push(entry),
                OutboxActionType::LikeRemove => like_removes.push(entry),
                OutboxActionType::PlaylistAdd | OutboxActionType::PlaylistRemove => {
                    playlist_ops.push(entry);
                }
            }
        }

        // 1. Batch Yandex `like_add`
        if !like_adds.is_empty() {
            let evs = self
                .flush_like_batch(lib_provider.as_ref(), like_adds, true)
                .await;
            let hit_auth = evs.contains(&SyncEvent::YandexAuthRequired);
            events.extend(evs);
            if hit_auth {
                // Release remaining claimed entries back to `pending` without incrementing retry_count
                let rem_ids: Vec<i64> = like_removes
                    .iter()
                    .chain(playlist_ops.iter())
                    .map(|e| e.id)
                    .collect();
                let _ = self
                    .storage
                    .release_outbox_to_pending(rem_ids, now + 60, Some("требуется вход".to_owned()))
                    .await;
                return events;
            }
        }

        // 2. Batch Yandex `like_remove`
        if !like_removes.is_empty() {
            let evs = self
                .flush_like_batch(lib_provider.as_ref(), like_removes, false)
                .await;
            let hit_auth = evs.contains(&SyncEvent::YandexAuthRequired);
            events.extend(evs);
            if hit_auth {
                let rem_ids: Vec<i64> = playlist_ops.iter().map(|e| e.id).collect();
                let _ = self
                    .storage
                    .release_outbox_to_pending(rem_ids, now + 60, Some("требуется вход".to_owned()))
                    .await;
                return events;
            }
        }

        // 3. Process cloud playlist operations one by one (already FIFO per playlist_id)
        for entry in playlist_ops {
            let evs = self
                .flush_playlist_entry(lib_provider.as_ref(), entry)
                .await;
            let hit_auth = evs.contains(&SyncEvent::YandexAuthRequired);
            events.extend(evs);
            if hit_auth {
                break;
            }
        }

        events
    }

    async fn flush_like_batch(
        &self,
        lib_provider: &dyn UserLibraryProvider,
        entries: Vec<OutboxEntry>,
        liked: bool,
    ) -> Vec<SyncEvent> {
        let now = Utc::now().timestamp();
        let ids: Vec<i64> = entries.iter().map(|e| e.id).collect();
        let native_ids: Vec<String> = entries
            .iter()
            .filter_map(|e| match &e.payload {
                OutboxPayload::Like { native_id, .. } => Some(native_id.clone()),
                _ => None,
            })
            .collect();

        if native_ids.is_empty() {
            let _ = self.storage.mark_outbox_completed(ids).await;
            return Vec::new();
        }

        match lib_provider.set_tracks_liked(&native_ids, liked).await {
            Ok(new_revision) => {
                let _ = self.storage.mark_outbox_completed(ids).await;
                let _ = self
                    .storage
                    .set_provider_state("likes_revision".to_owned(), new_revision.to_string())
                    .await;
                vec![SyncEvent::LibraryUpdated]
            }
            Err(ProviderError::Unauthorized) => {
                let _ = self
                    .storage
                    .release_outbox_to_pending(ids, now + 60, Some("требуется вход".to_owned()))
                    .await;
                vec![SyncEvent::YandexAuthRequired]
            }
            Err(err) => {
                let err_str = err.to_string();
                let mut events = Vec::new();
                for id in ids {
                    if let Ok(OutboxStatus::Failed) =
                        self.storage.mark_outbox_retry(id, err_str.clone(), now).await
                    {
                        events.push(SyncEvent::OutboxFailed {
                            message: format!("Не удалось синхронизировать лайк: {err_str}"),
                        });
                    }
                }
                events
            }
        }
    }

    async fn flush_playlist_entry(
        &self,
        lib_provider: &dyn UserLibraryProvider,
        entry: OutboxEntry,
    ) -> Vec<SyncEvent> {
        let now = Utc::now().timestamp();
        let (playlist_id, remote_kind, initial_diff, track_ref, is_add) = match &entry.payload {
            OutboxPayload::PlaylistAdd {
                playlist_id,
                remote_kind,
                insert_at,
                track,
            } => (
                playlist_id.clone(),
                remote_kind.clone(),
                PlaylistDiff::insert(*insert_at, vec![track.clone()]),
                track.clone(),
                true,
            ),
            OutboxPayload::PlaylistRemove {
                playlist_id,
                remote_kind,
                remove_at,
                track,
            } => (
                playlist_id.clone(),
                remote_kind.clone(),
                PlaylistDiff::delete(*remove_at, remove_at.saturating_add(1), vec![track.clone()]),
                track.clone(),
                false,
            ),
            OutboxPayload::Like { .. } => {
                let _ = self.storage.mark_outbox_completed(vec![entry.id]).await;
                return Vec::new();
            }
        };

        // Prefer the latest locally known revision of the playlist so chained mutations stay up-to-date
        let latest_local_rev = self
            .storage
            .get_playlist(playlist_id.clone())
            .await
            .ok()
            .flatten()
            .and_then(|pl| pl.summary.remote_revision);
        let base_rev = latest_local_rev.or(entry.base_revision).unwrap_or(1);

        match lib_provider
            .change_playlist(&remote_kind, base_rev, initial_diff)
            .await
        {
            Ok(new_revision) => {
                let _ = self.storage.mark_outbox_completed(vec![entry.id]).await;
                let _ = self
                    .storage
                    .update_playlist_revision(playlist_id, new_revision)
                    .await;
                vec![SyncEvent::LibraryUpdated]
            }
            Err(ProviderError::RevisionConflict { .. }) => {
                tracing::info!(
                    playlist_id = %playlist_id,
                    remote_kind = %remote_kind,
                    base_rev,
                    "playlist revision conflict; reloading playlist and recomputing diff by track ID"
                );
                self.resolve_playlist_revision_conflict(
                    lib_provider,
                    entry.id,
                    &playlist_id,
                    &remote_kind,
                    &track_ref,
                    is_add,
                )
                .await
            }
            Err(ProviderError::Unauthorized) => {
                let _ = self
                    .storage
                    .release_outbox_to_pending(
                        vec![entry.id],
                        now + 60,
                        Some("требуется вход".to_owned()),
                    )
                    .await;
                vec![SyncEvent::YandexAuthRequired]
            }
            Err(err) => {
                let err_str = err.to_string();
                let mut events = Vec::new();
                if let Ok(OutboxStatus::Failed) = self
                    .storage
                    .mark_outbox_retry(entry.id, err_str.clone(), now)
                    .await
                {
                    events.push(SyncEvent::PlaylistSyncFailed {
                        playlist_id,
                        message: format!("Не удалось синхронизировать плейлист: {err_str}"),
                    });
                }
                events
            }
        }
    }

    /// Architecture section 8.2 conflict resolution rule:
    /// Re-fetch remote playlist -> recompute diff by **track ID** (never stale indices) -> retry ONCE!
    /// If conflict happens again -> mark outbox entry `failed` + notify UI; other keys keep running.
    async fn resolve_playlist_revision_conflict(
        &self,
        lib_provider: &dyn UserLibraryProvider,
        outbox_id: i64,
        playlist_id: &str,
        remote_kind: &str,
        track_ref: &PlaylistTrackRef,
        is_add: bool,
    ) -> Vec<SyncEvent> {
        let now = Utc::now().timestamp();
        let fresh_remote: RemotePlaylistFull = match lib_provider.fetch_playlist(remote_kind).await {
            Ok(pl) => pl,
            Err(ProviderError::Unauthorized) => {
                let _ = self
                    .storage
                    .release_outbox_to_pending(
                        vec![outbox_id],
                        now + 60,
                        Some("требуется вход".to_owned()),
                    )
                    .await;
                return vec![SyncEvent::YandexAuthRequired];
            }
            Err(err) => {
                let _ = self
                    .storage
                    .mark_outbox_retry(outbox_id, err.to_string(), now)
                    .await;
                return Vec::new();
            }
        };

        let fresh_rev = fresh_remote.summary.revision;

        // Recompute diff strictly by track ID against the fresh server snapshot!
        let recomputed_diff = if is_add {
            let already_present = fresh_remote
                .tracks
                .iter()
                .any(|t| t.native_id() == track_ref.native_id);
            if already_present {
                None // Already present on server -> idempotent success!
            } else {
                Some(PlaylistDiff::insert(
                    fresh_remote.tracks.len(),
                    vec![track_ref.clone()],
                ))
            }
        } else {
            // Find the track's ACTUAL current index on the server by `native_id`!
            let current_pos = fresh_remote
                .tracks
                .iter()
                .position(|t| t.native_id() == track_ref.native_id);
            current_pos.map(|idx| {
                PlaylistDiff::delete(idx, idx.saturating_add(1), vec![track_ref.clone()])
            })
        };

        let Some(diff) = recomputed_diff else {
            // Target state already matches server -> mark completed and refresh local cache
            let _ = self.storage.mark_outbox_completed(vec![outbox_id]).await;
            let _ = self.storage.upsert_yandex_playlist_full(fresh_remote).await;
            return vec![SyncEvent::LibraryUpdated];
        };

        // Single retry against fresh server revision
        match lib_provider
            .change_playlist(remote_kind, fresh_rev, diff)
            .await
        {
            Ok(new_revision) => {
                let _ = self.storage.mark_outbox_completed(vec![outbox_id]).await;
                // Refresh full snapshot from server (or update revision cleanly)
                if let Ok(mut updated) = lib_provider.fetch_playlist(remote_kind).await {
                    updated.summary.revision = updated.summary.revision.max(new_revision);
                    let _ = self.storage.upsert_yandex_playlist_full(updated).await;
                } else {
                    let _ = self
                        .storage
                        .update_playlist_revision(playlist_id.to_owned(), new_revision)
                        .await;
                }
                vec![SyncEvent::LibraryUpdated]
            }
            Err(ProviderError::RevisionConflict { .. }) => {
                let msg = "Не удалось синхронизировать плейлист (повторный конфликт ревизии)"
                    .to_owned();
                let _ = self
                    .storage
                    .mark_outbox_failed(outbox_id, msg.clone())
                    .await;
                let _ = self.storage.upsert_yandex_playlist_full(fresh_remote).await;
                vec![
                    SyncEvent::LibraryUpdated,
                    SyncEvent::PlaylistSyncFailed {
                        playlist_id: playlist_id.to_owned(),
                        message: msg,
                    },
                ]
            }
            Err(ProviderError::Unauthorized) => {
                let _ = self
                    .storage
                    .release_outbox_to_pending(
                        vec![outbox_id],
                        now + 60,
                        Some("требуется вход".to_owned()),
                    )
                    .await;
                vec![SyncEvent::YandexAuthRequired]
            }
            Err(err) => {
                let err_str = err.to_string();
                let mut events = Vec::new();
                if let Ok(OutboxStatus::Failed) = self
                    .storage
                    .mark_outbox_retry(outbox_id, err_str.clone(), now)
                    .await
                {
                    events.push(SyncEvent::PlaylistSyncFailed {
                        playlist_id: playlist_id.to_owned(),
                        message: format!("Не удалось синхронизировать плейлист: {err_str}"),
                    });
                }
                events
            }
        }
    }

    /// Runs a full revision-aware cloud sync pass:
    /// 1. Drains due outbox mutations first
    /// 2. Syncs Yandex liked tracks by `likes_revision`, batch-loading missing track metadata
    /// 3. Syncs Yandex playlists, only downloading track lists when `remote_revision` increased
    pub async fn sync_all_from_cloud(&self) -> Vec<SyncEvent> {
        let mut events = self.process_outbox_once().await;
        if events.contains(&SyncEvent::YandexAuthRequired) {
            return events;
        }

        let (Some(lib_provider), music_provider) = self.providers() else {
            return events;
        };

        // --- 1. Likes sync by revision ---
        let since_rev = self
            .storage
            .get_provider_state("likes_revision".to_owned())
            .await
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u64>().ok());

        match lib_provider.fetch_liked_tracks(since_rev).await {
            Ok(LikedSyncSnapshot::Unchanged { .. }) => {
                tracing::debug!(revision = ?since_rev, "Yandex likes revision unchanged");
            }
            Ok(LikedSyncSnapshot::Updated { revision, entries }) => {
                let resolved = self
                    .hydrate_liked_entries(music_provider.as_deref(), entries)
                    .await;
                if let Err(err) = self
                    .storage
                    .apply_yandex_likes_snapshot(resolved, revision)
                    .await
                {
                    tracing::error!(error = %err, "failed saving synced Yandex likes");
                } else {
                    events.push(SyncEvent::LibraryUpdated);
                }
            }
            Err(ProviderError::Unauthorized) => {
                events.push(SyncEvent::YandexAuthRequired);
                return events;
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed syncing Yandex liked tracks");
                events.push(SyncEvent::ProviderDegraded(err.to_string()));
            }
        }

        // --- 2. Playlists sync by revision ---
        match lib_provider.fetch_user_playlists().await {
            Ok(summaries) => {
                match self.storage.sync_yandex_playlist_summaries(summaries).await {
                    Ok(kinds_to_fetch) => {
                        for kind in kinds_to_fetch {
                            match lib_provider.fetch_playlist(&kind).await {
                                Ok(full) => {
                                    let _ = self.storage.upsert_yandex_playlist_full(full).await;
                                }
                                Err(ProviderError::Unauthorized) => {
                                    events.push(SyncEvent::YandexAuthRequired);
                                    return events;
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        playlist_kind = %kind,
                                        error = %err,
                                        "failed fetching updated Yandex playlist contents"
                                    );
                                }
                            }
                        }
                        events.push(SyncEvent::LibraryUpdated);
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "failed syncing Yandex playlist headers");
                    }
                }
            }
            Err(ProviderError::Unauthorized) => {
                events.push(SyncEvent::YandexAuthRequired);
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed fetching Yandex user playlists");
                events.push(SyncEvent::ProviderDegraded(err.to_string()));
            }
        }

        events
    }

    async fn hydrate_liked_entries(
        &self,
        music_provider: Option<&dyn MusicProvider>,
        entries: Vec<dore_domain::LikedTrackEntry>,
    ) -> Vec<(UnifiedTrack, i64)> {
        let mut by_id: HashMap<String, UnifiedTrack> = HashMap::new();
        let mut missing_ids = Vec::new();

        // Check local catalog first to avoid unnecessary `POST /tracks` calls
        for entry in &entries {
            if let Ok(uri) = TrackUri::yandex(&entry.native_id)
                && let Ok(Some(cached)) = self.storage.get_track(uri).await
            {
                by_id.insert(entry.native_id.clone(), cached);
                continue;
            }
            missing_ids.push(entry.native_id.clone());
        }

        if let Some(music) = music_provider {
            for chunk in missing_ids.chunks(TRACK_METADATA_BATCH_SIZE) {
                match music.get_tracks(chunk).await {
                    Ok(fetched) => {
                        for track in fetched {
                            by_id.insert(track.native_id().to_owned(), track);
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            batch_len = chunk.len(),
                            error = %err,
                            "failed hydrating batch of Yandex liked track metadata"
                        );
                    }
                }
            }
        }

        let base_ts = Utc::now().timestamp();
        let mut hydrated = Vec::with_capacity(entries.len());
        for (idx, entry) in entries.into_iter().enumerate() {
            if let Some(track) = by_id.get(&entry.native_id).cloned() {
                let liked_ts = entry
                    .liked_at
                    .map_or_else(|| base_ts.saturating_sub(idx as i64), |dt| dt.timestamp());
                hydrated.push((track, liked_ts));
            }
        }
        hydrated
    }
}
