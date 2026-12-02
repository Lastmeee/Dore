#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Stage C4 + C5 mock-provider test suite for `dore-core`:
//! - `StreamResolver`: quality fallback ladder, Plus gating, TTL cache & re-resolve invalidation
//! - `LibrarySyncEngine`: `RevisionConflict` recomputation by track ID (succeed on retry & fail on second conflict),
//!   `401 Unauthorized` pause preserving outbox, timeouts & retries
//! - `RotorWaveController` + `FeedbackSender`: async feedback delivery, expired session auto-restart, 5-min TTL drop
//! - `DoreCore` (`CoreHandle`): 3 consecutive failures -> pause rule, queue + position persistence across restarts & Safe Mode

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use dore_audio::{AudioEngineConfig, StreamReResolver};
use dore_core::{
    AuthStatus, CoreHandle, DoreCore, DoreCoreConfig, DoreCoreDependencies, FeedbackSender,
    LibrarySyncEngine, PlaybackStatus, ProviderBundle, ProviderHealth, QueuedFeedback,
    RotorWaveController, StreamResolver, SyncEvent, UiCommand, run_feedback_worker,
};
use dore_domain::{
    AccountInfo, Artist, AudioCodec, AuthProvider, ContainerHint, LikedSyncSnapshot, MusicProvider,
    PlaylistDiff, PlaylistDiffOp, ProviderError, ProviderKind, QualityPreference,
    RadioWaveProvider, RemotePlaylistFull, RemotePlaylistSummary, ResolvedStream, SecretToken,
    StreamSource, TrackAvailability, TrackUri, UnavailableReason, UnifiedTrack,
    UserLibraryProvider, WaveBatch, WaveFeedbackEvent, WaveFeedbackKind, WaveSeed, WaveSession,
    WaveSettings, WaveTrackItem,
};
use dore_net::{NetClient, NetClientConfig};
use dore_platform::{CredentialStore, PlatformMediaControls};
use dore_search::{SearchAggregator, SearchConfig};
use dore_storage::{Storage, StorageConfig};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn ym_track(id: &str, title: &str) -> UnifiedTrack {
    UnifiedTrack {
        uri: TrackUri::yandex(id).unwrap(),
        title: title.to_owned(),
        artists: vec![Artist::named("Test Artist")],
        album: None,
        duration_ms: 180_000,
        artwork_url: None,
        isrc: None,
        explicit: false,
        popularity: Some(100),
        availability: TrackAvailability::Available,
        loudness: None,
    }
}

// ============================================================================
// 1. StreamResolver tests: fallback chain, Plus gating, re-resolve invalidation
// ============================================================================

struct QualityLadderMockProvider {
    requested_qualities: Mutex<Vec<QualityPreference>>,
    fail_lossless: bool,
    url_counter: AtomicUsize,
}

#[async_trait]
impl MusicProvider for QualityLadderMockProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Yandex
    }

    async fn search_tracks(
        &self,
        _query: &str,
        _limit: usize,
    ) -> Result<Vec<UnifiedTrack>, ProviderError> {
        Ok(Vec::new())
    }

    async fn get_tracks(&self, _native_ids: &[String]) -> Result<Vec<UnifiedTrack>, ProviderError> {
        Ok(Vec::new())
    }

    async fn resolve_stream(
        &self,
        native_id: &str,
        quality: QualityPreference,
    ) -> Result<ResolvedStream, ProviderError> {
        self.requested_qualities.lock().unwrap().push(quality);
        if self.fail_lossless && quality == QualityPreference::Lossless {
            return Err(ProviderError::Unavailable(
                UnavailableReason::SubscriptionRequired,
            ));
        }
        let n = self.url_counter.fetch_add(1, Ordering::AcqRel) + 1;
        Ok(ResolvedStream {
            source: StreamSource::Progressive {
                url: format!("https://cdn.example/{native_id}?v={n}"),
                encryption: None,
                container: ContainerHint::Mp3,
                content_length: Some(1024),
            },
            codec: if quality == QualityPreference::Lossless {
                AudioCodec::Flac
            } else {
                AudioCodec::Mp3
            },
            bitrate_kbps: Some(320),
            expires_at: Some(Utc::now() + chrono::Duration::minutes(10)),
            loudness: None,
        })
    }
}

#[tokio::test]
async fn stream_resolver_falls_back_caches_and_reresolves_on_expiry() {
    let mock = Arc::new(QualityLadderMockProvider {
        requested_qualities: Mutex::new(Vec::new()),
        fail_lossless: true,
        url_counter: AtomicUsize::new(0),
    });

    let resolver = StreamResolver::new(Some(mock.clone()), None, QualityPreference::Lossless);
    let uri = TrackUri::yandex("t-1").unwrap();

    // First resolve: Lossless fails -> automatically steps down to High!
    let first = resolver.resolve(&uri).await.unwrap();
    assert_eq!(first.codec, AudioCodec::Mp3);
    assert_eq!(
        *mock.requested_qualities.lock().unwrap(),
        vec![QualityPreference::Lossless, QualityPreference::High]
    );

    // Second resolve: hits fresh TTL cache (no new provider call!)
    let cached = resolver.resolve(&uri).await.unwrap();
    assert_eq!(cached, first);
    assert_eq!(mock.url_counter.load(Ordering::Acquire), 1);

    // Mid-playback `re_resolve` invalidates cache and fetches fresh URL v=2
    let fresh = resolver.re_resolve(&uri).await.unwrap();
    assert_ne!(fresh.source, first.source);
    assert_eq!(mock.url_counter.load(Ordering::Acquire), 2);

    // Without Plus subscription, Yandex skips Lossless altogether
    mock.requested_qualities.lock().unwrap().clear();
    resolver.clear_cache();
    resolver.set_yandex_has_plus(false);
    let _ = resolver.resolve(&uri).await.unwrap();
    assert_eq!(
        *mock.requested_qualities.lock().unwrap(),
        vec![QualityPreference::High]
    );
}

// ============================================================================
// 2. LibrarySyncEngine tests: RevisionConflict recompute by ID, 401 pause, timeout
// ============================================================================

struct ConflictMockLibrary {
    unauthorized: AtomicBool,
    timeout_likes: AtomicBool,
    always_conflict: AtomicBool,
    conflict_once: AtomicBool,
    server_rev: AtomicU64,
    server_tracks: Mutex<Vec<UnifiedTrack>>,
    applied_diffs: Mutex<Vec<(u64, PlaylistDiff)>>,
    liked_batches: Mutex<Vec<(Vec<String>, bool)>>,
}

#[async_trait]
impl UserLibraryProvider for ConflictMockLibrary {
    async fn fetch_liked_tracks(
        &self,
        _since_revision: Option<u64>,
    ) -> Result<LikedSyncSnapshot, ProviderError> {
        if self.unauthorized.load(Ordering::Acquire) {
            return Err(ProviderError::Unauthorized);
        }
        Ok(LikedSyncSnapshot::Unchanged { revision: 1 })
    }

    async fn set_tracks_liked(
        &self,
        native_ids: &[String],
        liked: bool,
    ) -> Result<u64, ProviderError> {
        if self.unauthorized.load(Ordering::Acquire) {
            return Err(ProviderError::Unauthorized);
        }
        if self.timeout_likes.load(Ordering::Acquire) {
            return Err(ProviderError::Timeout);
        }
        self.liked_batches
            .lock()
            .unwrap()
            .push((native_ids.to_vec(), liked));
        Ok(self.server_rev.fetch_add(1, Ordering::AcqRel) + 1)
    }

    async fn fetch_user_playlists(&self) -> Result<Vec<RemotePlaylistSummary>, ProviderError> {
        if self.unauthorized.load(Ordering::Acquire) {
            return Err(ProviderError::Unauthorized);
        }
        let tracks = self.server_tracks.lock().unwrap().clone();
        Ok(vec![RemotePlaylistSummary {
            playlist_kind: "100".to_owned(),
            owner_uid: "1".to_owned(),
            title: "Cloud List".to_owned(),
            description: None,
            track_count: tracks.len(),
            revision: self.server_rev.load(Ordering::Acquire),
            cover_url: None,
            updated_at: Some(Utc::now()),
        }])
    }

    async fn fetch_playlist(
        &self,
        playlist_kind: &str,
    ) -> Result<RemotePlaylistFull, ProviderError> {
        if self.unauthorized.load(Ordering::Acquire) {
            return Err(ProviderError::Unauthorized);
        }
        let tracks = self.server_tracks.lock().unwrap().clone();
        Ok(RemotePlaylistFull {
            summary: RemotePlaylistSummary {
                playlist_kind: playlist_kind.to_owned(),
                owner_uid: "1".to_owned(),
                title: "Cloud List".to_owned(),
                description: None,
                track_count: tracks.len(),
                revision: self.server_rev.load(Ordering::Acquire),
                cover_url: None,
                updated_at: Some(Utc::now()),
            },
            tracks,
        })
    }

    async fn change_playlist(
        &self,
        _playlist_kind: &str,
        base_revision: u64,
        diff: PlaylistDiff,
    ) -> Result<u64, ProviderError> {
        if self.unauthorized.load(Ordering::Acquire) {
            return Err(ProviderError::Unauthorized);
        }
        self.applied_diffs
            .lock()
            .unwrap()
            .push((base_revision, diff.clone()));

        if self.always_conflict.load(Ordering::Acquire) {
            return Err(ProviderError::RevisionConflict {
                server_revision: Some(self.server_rev.load(Ordering::Acquire)),
            });
        }
        if self.conflict_once.swap(false, Ordering::AcqRel) {
            // Simulate another device inserting a new track at index 0 -> shifts target track from index 0 to index 1!
            let mut guard = self.server_tracks.lock().unwrap();
            guard.insert(0, ym_track("999", "Inserted Remotely"));
            let new_rev = self.server_rev.fetch_add(1, Ordering::AcqRel) + 1;
            return Err(ProviderError::RevisionConflict {
                server_revision: Some(new_rev),
            });
        }

        // Apply delete on mock server state
        let mut guard = self.server_tracks.lock().unwrap();
        for op in &diff.operations {
            if let PlaylistDiffOp::Delete { from, to, .. } = op
                && *from < *to
                && *to <= guard.len()
            {
                guard.drain(*from..*to);
            }
        }
        Ok(self.server_rev.fetch_add(1, Ordering::AcqRel) + 1)
    }
}

#[tokio::test]
async fn sync_engine_recomputes_playlist_diff_by_track_id_on_revision_conflict() {
    let storage = Storage::open_in_memory().unwrap();
    let t1 = ym_track("101", "Target To Remove");
    let t2 = ym_track("102", "Keep Me");

    // Initial synced cloud playlist at revision 1: [t1 (idx 0), t2 (idx 1)]
    storage
        .upsert_yandex_playlist_full(RemotePlaylistFull {
            summary: RemotePlaylistSummary {
                playlist_kind: "100".to_owned(),
                owner_uid: "1".to_owned(),
                title: "Cloud List".to_owned(),
                description: None,
                track_count: 2,
                revision: 1,
                cover_url: None,
                updated_at: Some(Utc::now()),
            },
            tracks: vec![t1.clone(), t2.clone()],
        })
        .await
        .unwrap();

    // User optimistically removes `t1` at local index 0
    storage
        .remove_track_from_playlist("yandex:100".to_owned(), 0)
        .await
        .unwrap();
    assert_eq!(storage.outbox_pending_count().await.unwrap(), 1);

    let mock_lib = Arc::new(ConflictMockLibrary {
        unauthorized: AtomicBool::new(false),
        timeout_likes: AtomicBool::new(false),
        always_conflict: AtomicBool::new(false),
        conflict_once: AtomicBool::new(true),
        server_rev: AtomicU64::new(1),
        server_tracks: Mutex::new(vec![t1.clone(), t2.clone()]),
        applied_diffs: Mutex::new(Vec::new()),
        liked_batches: Mutex::new(Vec::new()),
    });

    let sync = LibrarySyncEngine::new(storage.clone(), Some(mock_lib.clone()), None);
    let events = sync.process_outbox_once().await;
    assert!(events.contains(&SyncEvent::LibraryUpdated));
    assert_eq!(storage.outbox_pending_count().await.unwrap(), 0);

    // Verify 2 calls happened: first at stale index 0 (rev 1), second recomputed to index 1 (rev 2) by track ID!
    let diffs = mock_lib.applied_diffs.lock().unwrap().clone();
    assert_eq!(diffs.len(), 2);
    assert_eq!(diffs[0].0, 1);
    assert_eq!(diffs[1].0, 2);
    match &diffs[1].1.operations[0] {
        PlaylistDiffOp::Delete { from, to, tracks } => {
            assert_eq!((*from, *to), (1, 2));
            assert_eq!(tracks[0].native_id, "101");
        }
        other => panic!("expected recomputed Delete op, got {other:?}"),
    }

    // Server now has [999, 102] — `t1` (101) was cleanly deleted without clobbering `999`!
    let server_ids: Vec<String> = mock_lib
        .server_tracks
        .lock()
        .unwrap()
        .iter()
        .map(|t| t.native_id().to_owned())
        .collect();
    assert_eq!(server_ids, vec!["999", "102"]);
}

#[tokio::test]
async fn sync_engine_marks_failed_on_second_conflict_and_preserves_outbox_on_401() {
    let storage = Storage::open_in_memory().unwrap();
    let t1 = ym_track("201", "Track One");
    let t2 = ym_track("202", "Track Two");

    storage
        .upsert_yandex_playlist_full(RemotePlaylistFull {
            summary: RemotePlaylistSummary {
                playlist_kind: "100".to_owned(),
                owner_uid: "1".to_owned(),
                title: "Cloud List".to_owned(),
                description: None,
                track_count: 1,
                revision: 5,
                cover_url: None,
                updated_at: Some(Utc::now()),
            },
            tracks: vec![t1.clone()],
        })
        .await
        .unwrap();

    // Enqueue a like (key A) AND a playlist removal (key B)
    storage.toggle_like_optimistic(t2.clone()).await.unwrap();
    storage
        .remove_track_from_playlist("yandex:100".to_owned(), 0)
        .await
        .unwrap();
    assert_eq!(storage.outbox_pending_count().await.unwrap(), 2);

    // Phase 1: 401 Unauthorized -> pauses sync WITHOUT dropping pending outbox entries!
    let mock_lib = Arc::new(ConflictMockLibrary {
        unauthorized: AtomicBool::new(true),
        timeout_likes: AtomicBool::new(false),
        always_conflict: AtomicBool::new(true),
        conflict_once: AtomicBool::new(false),
        server_rev: AtomicU64::new(5),
        server_tracks: Mutex::new(vec![t1.clone()]),
        applied_diffs: Mutex::new(Vec::new()),
        liked_batches: Mutex::new(Vec::new()),
    });

    let sync = LibrarySyncEngine::new(storage.clone(), Some(mock_lib.clone()), None);
    let evs_401 = sync.process_outbox_once().await;
    assert!(evs_401.contains(&SyncEvent::YandexAuthRequired));
    assert_eq!(storage.outbox_pending_count().await.unwrap(), 2);

    // Phase 2: Re-authenticated, make entries immediately due; playlist always conflicts twice ->
    // like SUCCEEDS while playlist entry transitions to `failed` with notification!
    mock_lib.unauthorized.store(false, Ordering::Release);
    storage
        .write(|conn| {
            conn.execute("UPDATE sync_outbox SET next_attempt_at = 0", [])?;
            Ok(())
        })
        .await
        .unwrap();

    let evs_conflict = sync.process_outbox_once().await;
    assert!(
        evs_conflict
            .iter()
            .any(|e| matches!(e, SyncEvent::PlaylistSyncFailed { .. }))
    );
    assert_eq!(mock_lib.liked_batches.lock().unwrap().len(), 1);
    assert_eq!(storage.list_failed_outbox().await.unwrap().len(), 1);
    assert_eq!(storage.outbox_pending_count().await.unwrap(), 0);
}

// ============================================================================
// 3. RotorWaveController + FeedbackSender tests
// ============================================================================

struct MockWaveProvider {
    start_calls: AtomicUsize,
    expire_next_batch_once: AtomicBool,
    received_feedback: Mutex<Vec<WaveFeedbackEvent>>,
}

#[async_trait]
impl RadioWaveProvider for MockWaveProvider {
    async fn start_wave(
        &self,
        _seeds: &[WaveSeed],
        _settings: &WaveSettings,
    ) -> Result<WaveSession, ProviderError> {
        let n = self.start_calls.fetch_add(1, Ordering::AcqRel) + 1;
        Ok(WaveSession {
            session_id: format!("sess-{n}"),
            station_id: "user:onyourwave".to_owned(),
            initial_batch: WaveBatch {
                batch_id: format!("batch-{n}-0"),
                tracks: vec![WaveTrackItem {
                    track: ym_track(&format!("{n}01"), &format!("Wave Track {n}")),
                    liked: false,
                }],
            },
        })
    }

    async fn next_batch(
        &self,
        _session: &WaveSession,
        _recent_queue: &[String],
    ) -> Result<WaveBatch, ProviderError> {
        if self.expire_next_batch_once.swap(false, Ordering::AcqRel) {
            return Err(ProviderError::NotFound);
        }
        Ok(WaveBatch {
            batch_id: "batch-next".to_owned(),
            tracks: vec![WaveTrackItem {
                track: ym_track("777", "Next Wave Track"),
                liked: false,
            }],
        })
    }

    async fn send_feedback(
        &self,
        _session: &WaveSession,
        event: WaveFeedbackEvent,
    ) -> Result<(), ProviderError> {
        self.received_feedback.lock().unwrap().push(event);
        Ok(())
    }
}

#[tokio::test]
async fn rotor_wave_restarts_expired_session_and_delivers_feedback_with_ttl() {
    let wave_mock = Arc::new(MockWaveProvider {
        start_calls: AtomicUsize::new(0),
        expire_next_batch_once: AtomicBool::new(true),
        received_feedback: Mutex::new(Vec::new()),
    });

    let (fb_sender, fb_rx) = FeedbackSender::channel();
    let cancel = CancellationToken::new();
    let worker_handle = tokio::spawn(run_feedback_worker(
        fb_rx,
        Some(wave_mock.clone()),
        None,
        cancel.child_token(),
    ));

    let mut ctrl = RotorWaveController::new("dore-test-client".to_owned(), fb_sender.clone());
    let first_tracks = ctrl
        .start_wave(
            wave_mock.as_ref(),
            vec![WaveSeed::OnYourWave],
            WaveSettings::default(),
        )
        .await
        .unwrap();
    assert_eq!(first_tracks.len(), 1);
    assert_eq!(ctrl.session_id(), Some("sess-1"));

    ctrl.notify_track_started("101");
    ctrl.notify_skip("101", Duration::from_secs(12));

    // Next batch fails with NotFound (expired session) -> transparently restarts `start_wave`!
    let refilled = ctrl.fetch_next_batch(wave_mock.as_ref()).await.unwrap();
    assert_eq!(refilled.len(), 1);
    assert_eq!(ctrl.session_id(), Some("sess-2"));
    assert_eq!(wave_mock.start_calls.load(Ordering::Acquire), 2);

    // Wait briefly for async feedback worker to flush events
    tokio::time::sleep(Duration::from_millis(80)).await;
    let feedback = wave_mock.received_feedback.lock().unwrap().clone();
    assert!(
        feedback
            .iter()
            .any(|e| matches!(e.kind, WaveFeedbackKind::RadioStarted))
    );
    assert!(
        feedback
            .iter()
            .any(|e| matches!(e.kind, WaveFeedbackKind::Skip { .. }))
    );

    // Verify stale event (> 5 minutes old) is dropped by worker without sending
    let before_count = wave_mock.received_feedback.lock().unwrap().len();
    let (stale_tx, stale_rx) = tokio::sync::mpsc::unbounded_channel();
    stale_tx
        .send(QueuedFeedback {
            session: WaveSession {
                session_id: "s".to_owned(),
                station_id: "user:onyourwave".to_owned(),
                initial_batch: WaveBatch {
                    batch_id: "b".to_owned(),
                    tracks: Vec::new(),
                },
            },
            event: WaveFeedbackEvent {
                timestamp: Utc::now(),
                from: "test".to_owned(),
                kind: WaveFeedbackKind::RadioStarted,
            },
            enqueued_at: Instant::now() - Duration::from_secs(310),
        })
        .unwrap();
    drop(stale_tx);
    run_feedback_worker(stale_rx, Some(wave_mock.clone()), None, CancellationToken::new()).await;
    assert_eq!(wave_mock.received_feedback.lock().unwrap().len(), before_count);

    cancel.cancel();
    let _ = worker_handle.await;
}

// ============================================================================
// 4. DoreCore (CoreHandle) tests: 3-failures -> pause & restart queue restore
// ============================================================================

struct AlwaysFailingMusicProvider;

#[async_trait]
impl MusicProvider for AlwaysFailingMusicProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Yandex
    }

    async fn search_tracks(
        &self,
        _query: &str,
        _limit: usize,
    ) -> Result<Vec<UnifiedTrack>, ProviderError> {
        Ok(Vec::new())
    }

    async fn get_tracks(&self, _native_ids: &[String]) -> Result<Vec<UnifiedTrack>, ProviderError> {
        Ok(Vec::new())
    }

    async fn resolve_stream(
        &self,
        _native_id: &str,
        _quality: QualityPreference,
    ) -> Result<ResolvedStream, ProviderError> {
        Err(ProviderError::Unavailable(UnavailableReason::Region))
    }
}

struct MockAuthProvider;

#[async_trait]
impl AuthProvider for MockAuthProvider {
    async fn validate_token(&self) -> Result<AccountInfo, ProviderError> {
        Ok(AccountInfo {
            provider: ProviderKind::Yandex,
            uid: "42".to_owned(),
            login: "tester".to_owned(),
            display_name: Some("Tester".to_owned()),
            avatar_url: None,
            has_plus: true,
        })
    }

    async fn set_token(&self, _token: SecretToken) -> Result<AccountInfo, ProviderError> {
        self.validate_token().await
    }

    async fn logout(&self) -> Result<(), ProviderError> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dore_core_pauses_after_three_consecutive_failures_and_persists_queue_across_restart() {
    let tmp = TempDir::new().unwrap();
    let storage_cfg = StorageConfig::in_data_dir(tmp.path());

    let tracks = vec![
        ym_track("1", "Fail Track 1"),
        ym_track("2", "Fail Track 2"),
        ym_track("3", "Fail Track 3"),
        ym_track("4", "Track 4 Never Reached"),
    ];

    // Launch 1: trigger 3 consecutive failures -> must halt with PlaybackStatus::Error
    {
        let storage = Storage::open(storage_cfg.clone()).unwrap();
        let net = NetClient::new(NetClientConfig::default()).unwrap();
        let failing: Arc<dyn MusicProvider> = Arc::new(AlwaysFailingMusicProvider);
        let auth: Arc<dyn AuthProvider> = Arc::new(MockAuthProvider);

        let core = DoreCore::spawn(
            DoreCoreDependencies {
                providers: ProviderBundle {
                    net,
                    yandex_music: Some(failing.clone()),
                    yandex_auth: Some(auth),
                    yandex_library: None,
                    yandex_wave: None,
                    soundcloud: None,
                    yandex_playlist_import: None,
                    sc_playlist_import: None,
                    search: Arc::new(SearchAggregator::new(vec![failing], SearchConfig::default())),
                },
                storage,
                credentials: CredentialStore::memory_only(None),
                media_controls: PlatformMediaControls::disabled(),
                proxy_rebuild: None,
                sc_client_id_getter: None,
                sc_client_id_invalidator: None,
                on_acknowledge_crash_report: None,
            },
            DoreCoreConfig {
                audio_config: AudioEngineConfig {
                    headless: true,
                    ..AudioEngineConfig::default()
                },
                has_initial_token: true,
                ..DoreCoreConfig::default()
            },
        )
        .unwrap();

        let mut app_rx = core.subscribe_app_state();
        assert!(!app_rx.borrow().is_mock_audio);

        // Wait for startup token validation to succeed
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !matches!(app_rx.borrow().auth, AuthStatus::Authenticated(_))
            && tokio::time::Instant::now() < deadline
        {
            let _ = tokio::time::timeout(Duration::from_millis(100), app_rx.changed()).await;
        }
        assert!(app_rx.borrow().auth.is_authenticated());
        assert_eq!(core.subscribe_health().borrow().yandex, ProviderHealth::Healthy);

        // Play queue of 4 failing tracks -> should stop at index 2 (3rd failure) with Error status!
        core.send(UiCommand::PlayTrack {
            track: tracks[0].clone(),
            context_queue: tracks.clone(),
            start_index: Some(0),
        })
        .unwrap();

        let err_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while !matches!(app_rx.borrow().playback, PlaybackStatus::Error(_))
            && tokio::time::Instant::now() < err_deadline
        {
            let _ = tokio::time::timeout(Duration::from_millis(100), app_rx.changed()).await;
        }
        let state = app_rx.borrow().clone();
        assert!(
            matches!(state.playback, PlaybackStatus::Error(ref msg) if msg.contains("3 трека подряд")),
            "expected 3-failure pause error, got {:?}",
            state.playback
        );
        assert_eq!(state.queue.current_index, Some(2));

        // Seek & save volume before graceful shutdown so Launch 2 restores them!
        core.send(UiCommand::SetVolume(0.55)).unwrap();
        core.send(UiCommand::Seek(Duration::from_secs(42))).unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        core.shutdown();
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    // Launch 2 (normal mode): queue, current track, volume, and position are restored paused!
    {
        let storage = Storage::open(storage_cfg.clone()).unwrap();
        let net = NetClient::new(NetClientConfig::default()).unwrap();
        let core = DoreCore::spawn(
            DoreCoreDependencies {
                providers: ProviderBundle {
                    net,
                    yandex_music: None,
                    yandex_auth: None,
                    yandex_library: None,
                    yandex_wave: None,
                    soundcloud: None,
                    yandex_playlist_import: None,
                    sc_playlist_import: None,
                    search: Arc::new(SearchAggregator::new(Vec::new(), SearchConfig::default())),
                },
                storage,
                credentials: CredentialStore::memory_only(None),
                media_controls: PlatformMediaControls::disabled(),
                proxy_rebuild: None,
                sc_client_id_getter: None,
                sc_client_id_invalidator: None,
                on_acknowledge_crash_report: None,
            },
            DoreCoreConfig {
                audio_config: AudioEngineConfig {
                    headless: true,
                    ..AudioEngineConfig::default()
                },
                safe_mode: false,
                ..DoreCoreConfig::default()
            },
        )
        .unwrap();

        let mut app_rx = core.subscribe_app_state();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while app_rx.borrow().queue.items.is_empty() && tokio::time::Instant::now() < deadline {
            let _ = tokio::time::timeout(Duration::from_millis(50), app_rx.changed()).await;
        }

        let restored = app_rx.borrow().clone();
        assert_eq!(restored.queue.items.len(), 4);
        assert_eq!(restored.queue.current_index, Some(2));
        assert_eq!(restored.playback, PlaybackStatus::Paused);
        assert!((restored.volume - 0.55).abs() < 0.01);
        assert_eq!(core.subscribe_progress().borrow().position_ms, 42_000);
        core.shutdown();
    }

    // Launch 3 (Safe Mode): skips queue restoration and displays Safe Mode toast!
    {
        let storage = Storage::open(storage_cfg).unwrap();
        let net = NetClient::new(NetClientConfig::default()).unwrap();
        let core = DoreCore::spawn(
            DoreCoreDependencies {
                providers: ProviderBundle {
                    net,
                    yandex_music: None,
                    yandex_auth: None,
                    yandex_library: None,
                    yandex_wave: None,
                    soundcloud: None,
                    yandex_playlist_import: None,
                    sc_playlist_import: None,
                    search: Arc::new(SearchAggregator::new(Vec::new(), SearchConfig::default())),
                },
                storage,
                credentials: CredentialStore::memory_only(None),
                media_controls: PlatformMediaControls::disabled(),
                proxy_rebuild: None,
                sc_client_id_getter: None,
                sc_client_id_invalidator: None,
                on_acknowledge_crash_report: None,
            },
            DoreCoreConfig {
                audio_config: AudioEngineConfig {
                    headless: true,
                    ..AudioEngineConfig::default()
                },
                safe_mode: true,
                ..DoreCoreConfig::default()
            },
        )
        .unwrap();

        tokio::time::sleep(Duration::from_millis(120)).await;
        let state = core.subscribe_app_state().borrow().clone();
        assert!(state.queue.items.is_empty(), "safe mode must not restore previous queue");
        assert!(
            state
                .toasts
                .iter()
                .any(|t| t.message.contains("Безопасный режим"))
        );
        core.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_downloaded_track_plays_without_network_providers() {
    let fixture =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/tone.flac");
    assert!(fixture.is_file(), "missing fixture: {}", fixture.display());

    let storage = Storage::open_in_memory().unwrap();
    let track = UnifiedTrack {
        uri: TrackUri::yandex("off-1").unwrap(),
        title: "Offline Tone".to_owned(),
        artists: vec![Artist::named("Test")],
        album: None,
        duration_ms: 2_000,
        artwork_url: None,
        isrc: None,
        explicit: false,
        popularity: None,
        availability: TrackAvailability::Available,
        loudness: None,
    };
    storage
        .upsert_offline_download(
            track.clone(),
            dore_storage::OfflineDownloadRecord {
                track_uri: track.uri.clone(),
                file_path: fixture,
                file_size_bytes: 12_345,
                codec: "FLAC".to_owned(),
                container: "flac".to_owned(),
                bitrate_kbps: Some(1000),
                quality: "lossless".to_owned(),
                downloaded_at: Utc::now(),
            },
        )
        .await
        .unwrap();

    let net = NetClient::new(NetClientConfig::default()).unwrap();
    let core = DoreCore::spawn(
        DoreCoreDependencies {
            providers: ProviderBundle {
                net,
                yandex_music: None,
                yandex_auth: None,
                yandex_library: None,
                yandex_wave: None,
                yandex_playlist_import: None,
                soundcloud: None,
                sc_playlist_import: None,
                search: Arc::new(SearchAggregator::new(Vec::new(), SearchConfig::default())),
            },
            storage,
            credentials: CredentialStore::memory_only(None),
            media_controls: PlatformMediaControls::disabled(),
            proxy_rebuild: None,
            sc_client_id_getter: None,
            sc_client_id_invalidator: None,
            on_acknowledge_crash_report: None,
        },
        DoreCoreConfig {
            audio_config: AudioEngineConfig {
                headless: true,
                ..AudioEngineConfig::default()
            },
            ..DoreCoreConfig::default()
        },
    )
    .unwrap();

    let mut app_rx = core.subscribe_app_state();
    core.send(UiCommand::PlayTrack {
        track: track.clone(),
        context_queue: vec![track],
        start_index: Some(0),
    })
    .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while app_rx.borrow().playback != PlaybackStatus::Playing
        && tokio::time::Instant::now() < deadline
    {
        let _ = tokio::time::timeout(Duration::from_millis(50), app_rx.changed()).await;
    }

    assert_eq!(app_rx.borrow().playback, PlaybackStatus::Playing);
    assert_eq!(
        app_rx.borrow().active_codec_label.as_deref(),
        Some("ОФЛАЙН · FLAC")
    );
    core.shutdown();
}
