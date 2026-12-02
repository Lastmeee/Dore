#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Stage D end-to-end integration & resilience test suite (`dore_plan.md` Block D):
//! - Expired / invalid Yandex token (keeps SoundCloud, hybrid playlists, and pending outbox intact; recovers on re-login)
//! - Corrupted SQLite DB & corrupted/partial `AppSettings` JSON recovery
//! - Broken SoundCloud `client_id`:
//!   - Stale cached `client_id` auto-rotates & persists to SQLite `PROVIDER_STATE`
//!   - Unrecoverable broken `client_id` trips SC circuit breaker without impacting Yandex/local library & recovers on `RetryProvider`
//! - Safe Mode & Crash Report health lifecycle (`DismissCrashReport`, `ExitSafeMode`)

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dore_audio::AudioEngineConfig;
use dore_core::{
    AppSettings, AuthStatus, CoreHandle, DoreCore, DoreCoreConfig, DoreCoreDependencies,
    LoadStatus, ProviderBundle, ProviderHealth, SoundCloudClientIdGetter,
    SoundCloudClientIdInvalidator, ToastKind, UiCommand,
};
use dore_domain::{
    AccountInfo, Artist, AuthProvider, LikedSyncSnapshot, MusicProvider, PlaylistDiff,
    ProviderError, ProviderKind, QualityPreference, RemotePlaylistFull, RemotePlaylistSummary,
    ResolvedStream, SecretToken, TrackAvailability, TrackUri, UnifiedTrack, UserLibraryProvider,
};
use dore_net::{CircuitBreakerConfig, NetClient, NetClientConfig, RetryConfig};
use dore_platform::{
    CredentialStore, JsonLoadStatus, PlatformMediaControls, load_json_or_default,
};
use dore_provider_sc::{SoundCloudProvider, SoundCloudProviderConfig};
use dore_search::{SearchAggregator, SearchConfig, SearchScope};
use dore_storage::{Storage, StorageConfig};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn ym_track(id: &str, title: &str) -> UnifiedTrack {
    UnifiedTrack {
        uri: TrackUri::yandex(id).unwrap(),
        title: title.to_owned(),
        artists: vec![Artist::named("Yandex Artist")],
        album: None,
        duration_ms: 210_000,
        artwork_url: None,
        isrc: None,
        explicit: false,
        popularity: Some(95),
        availability: TrackAvailability::Available,
        loudness: None,
    }
}

fn sc_track(id: &str, title: &str) -> UnifiedTrack {
    UnifiedTrack {
        uri: TrackUri::soundcloud(id).unwrap(),
        title: title.to_owned(),
        artists: vec![Artist::named("SoundCloud Artist")],
        album: None,
        duration_ms: 190_000,
        artwork_url: None,
        isrc: None,
        explicit: false,
        popularity: Some(85),
        availability: TrackAvailability::Available,
        loudness: None,
    }
}

// ============================================================================
// Scenario 2: Expired or invalid Yandex token -> SC & hybrid library intact -> re-login flushes outbox
// ============================================================================

struct ToggleAuthProvider {
    valid_token: String,
    current_token: Mutex<Option<String>>,
}

#[async_trait]
impl AuthProvider for ToggleAuthProvider {
    async fn validate_token(&self) -> Result<AccountInfo, ProviderError> {
        let cur = self.current_token.lock().unwrap().clone();
        if cur.as_deref() == Some(self.valid_token.as_str()) {
            Ok(AccountInfo {
                provider: ProviderKind::Yandex,
                uid: "777".to_owned(),
                login: "dore_user".to_owned(),
                display_name: Some("Dore User".to_owned()),
                avatar_url: None,
                has_plus: true,
            })
        } else {
            Err(ProviderError::Unauthorized)
        }
    }

    async fn set_token(&self, token: SecretToken) -> Result<AccountInfo, ProviderError> {
        *self.current_token.lock().unwrap() = Some(token.expose_secret().to_owned());
        self.validate_token().await
    }

    async fn logout(&self) -> Result<(), ProviderError> {
        *self.current_token.lock().unwrap() = None;
        Ok(())
    }
}

struct AuthAwareYandexLibrary {
    auth: Arc<ToggleAuthProvider>,
    likes_synced: AtomicUsize,
}

#[async_trait]
impl UserLibraryProvider for AuthAwareYandexLibrary {
    async fn fetch_liked_tracks(
        &self,
        _since_revision: Option<u64>,
    ) -> Result<LikedSyncSnapshot, ProviderError> {
        self.auth.validate_token().await?;
        Ok(LikedSyncSnapshot::Updated {
            revision: 10,
            entries: Vec::new(),
        })
    }

    async fn set_tracks_liked(
        &self,
        native_ids: &[String],
        _liked: bool,
    ) -> Result<u64, ProviderError> {
        self.auth.validate_token().await?;
        self.likes_synced.fetch_add(native_ids.len(), Ordering::AcqRel);
        Ok(11)
    }

    async fn fetch_user_playlists(&self) -> Result<Vec<RemotePlaylistSummary>, ProviderError> {
        self.auth.validate_token().await?;
        Ok(Vec::new())
    }

    async fn fetch_playlist(&self, _kind: &str) -> Result<RemotePlaylistFull, ProviderError> {
        self.auth.validate_token().await?;
        Err(ProviderError::NotFound)
    }

    async fn change_playlist(
        &self,
        _kind: &str,
        _base_revision: u64,
        _diff: PlaylistDiff,
    ) -> Result<u64, ProviderError> {
        self.auth.validate_token().await?;
        Ok(2)
    }
}

struct StaticSearchProvider {
    kind: ProviderKind,
    results: Vec<UnifiedTrack>,
}

#[async_trait]
impl MusicProvider for StaticSearchProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn search_tracks(
        &self,
        _query: &str,
        _limit: usize,
    ) -> Result<Vec<UnifiedTrack>, ProviderError> {
        Ok(self.results.clone())
    }

    async fn get_tracks(&self, _native_ids: &[String]) -> Result<Vec<UnifiedTrack>, ProviderError> {
        Ok(Vec::new())
    }

    async fn resolve_stream(
        &self,
        _native_id: &str,
        _quality: QualityPreference,
    ) -> Result<ResolvedStream, ProviderError> {
        Err(ProviderError::Unauthorized)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_yandex_token_keeps_soundcloud_hybrid_library_and_outbox_intact_until_relogin() {
    let storage = Storage::open_in_memory().unwrap();
    // Seed a local hybrid playlist + an unsent Yandex like in outbox before expired startup
    let pl = storage
        .create_hybrid_playlist("Local Hybrid Mix".to_owned(), None)
        .await
        .unwrap();
    storage
        .add_track_to_playlist(pl.id.clone(), sc_track("sc-1", "Sunset Drive"))
        .await
        .unwrap();
    storage
        .toggle_like_optimistic(ym_track("ym-pending-1", "Pending Like"))
        .await
        .unwrap();
    assert_eq!(storage.outbox_pending_count().await.unwrap(), 1);

    let auth = Arc::new(ToggleAuthProvider {
        valid_token: "fresh-valid-token".to_owned(),
        current_token: Mutex::new(Some("expired-old-token".to_owned())),
    });
    let ym_lib = Arc::new(AuthAwareYandexLibrary {
        auth: Arc::clone(&auth),
        likes_synced: AtomicUsize::new(0),
    });
    let sc_mock: Arc<dyn MusicProvider> = Arc::new(StaticSearchProvider {
        kind: ProviderKind::SoundCloud,
        results: vec![sc_track("sc-42", "Midnight Synth")],
    });
    let search = Arc::new(SearchAggregator::new(
        vec![sc_mock.clone()],
        SearchConfig::default(),
    ));

    let net = NetClient::new(NetClientConfig::default()).unwrap();
    let core = DoreCore::spawn(
        DoreCoreDependencies {
            providers: ProviderBundle {
                net,
                yandex_music: None,
                yandex_auth: Some(auth.clone()),
                yandex_library: Some(ym_lib.clone()),
                yandex_wave: None,
                soundcloud: Some(sc_mock),
                yandex_playlist_import: None,
                sc_playlist_import: None,
                search,
            },
            storage: storage.clone(),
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

    // 1. Expired startup token -> AuthStatus::Expired & ProviderHealth::AuthRequired
    let mut app_rx = core.subscribe_app_state();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !matches!(app_rx.borrow().auth, AuthStatus::Expired { .. })
        && tokio::time::Instant::now() < deadline
    {
        let _ = tokio::time::timeout(Duration::from_millis(50), app_rx.changed()).await;
    }
    assert!(matches!(app_rx.borrow().auth, AuthStatus::Expired { .. }));
    assert_eq!(
        core.subscribe_health().borrow().yandex,
        ProviderHealth::AuthRequired
    );

    // 2. Local hybrid playlist & SoundCloud search work normally while Yandex requires login
    assert_eq!(app_rx.borrow().library.playlists.len(), 1);
    assert_eq!(app_rx.borrow().library.sync_pending_count, 1);

    core.send(UiCommand::Search {
        query: "Midnight Synth".to_owned(),
        scope: SearchScope::All,
    })
    .unwrap();
    let search_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while app_rx.borrow().search.status != LoadStatus::Ready
        && tokio::time::Instant::now() < search_deadline
    {
        let _ = tokio::time::timeout(Duration::from_millis(50), app_rx.changed()).await;
    }
    assert_eq!(app_rx.borrow().search.hits.len(), 1);
    assert_eq!(app_rx.borrow().search.hits[0].track.title, "Midnight Synth");

    // Pending outbox item is still preserved intact!
    assert_eq!(storage.outbox_pending_count().await.unwrap(), 1);

    // 3. Re-login with valid token -> Authenticated + outbox flushes automatically!
    core.send(UiCommand::LoginWithToken(
        SecretToken::new("fresh-valid-token").unwrap(),
    ))
    .unwrap();

    let login_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while (ym_lib.likes_synced.load(Ordering::Acquire) == 0
        || !app_rx.borrow().auth.is_authenticated())
        && tokio::time::Instant::now() < login_deadline
    {
        let _ = tokio::time::timeout(Duration::from_millis(60), app_rx.changed()).await;
    }
    assert!(app_rx.borrow().auth.is_authenticated());
    assert_eq!(core.subscribe_health().borrow().yandex, ProviderHealth::Healthy);
    assert!(
        ym_lib.likes_synced.load(Ordering::Acquire) >= 1,
        "unsent Yandex outbox likes must flush cleanly after re-login"
    );
    core.shutdown();
}

// ============================================================================
// Scenario 6: Corrupted SQLite DB & corrupted/partial `AppSettings` JSON recovery
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupted_db_and_settings_recover_and_boot_dore_core_cleanly() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    let cfg = StorageConfig::in_data_dir(&data_dir);

    // 1. Create a healthy DB with hybrid playlist & SC like, and take a backup
    {
        let storage = Storage::open(cfg.clone()).unwrap();
        let pl = storage
            .create_hybrid_playlist("Pre-Corruption Mix".to_owned(), None)
            .await
            .unwrap();
        let track = sc_track("sc-keep", "Backup Survivor");
        storage
            .add_track_to_playlist(pl.id, track.clone())
            .await
            .unwrap();
        storage.toggle_like_optimistic(track).await.unwrap();
        let backup = storage.run_backup_now().await.unwrap();
        assert!(backup.is_some());
    }

    // 2. Corrupt `dore.db` AND `settings.json` on disk!
    fs::write(&cfg.db_path, b"NOT A VALID SQLITE DATABASE FILE -- CORRUPTED!!!").unwrap();
    let settings_path = tmp.path().join("settings.json");
    fs::write(&settings_path, "{ \"quality\": \"lossless\", CORRUPT").unwrap();

    // 3. Load settings -> quarantined & defaults restored
    let (settings, status) = load_json_or_default::<AppSettings>(&settings_path);
    assert!(matches!(
        status,
        JsonLoadStatus::RecoveredCorrupted {
            quarantined_to: Some(_),
            ..
        }
    ));
    assert_eq!(settings.quality, QualityPreference::Lossless);

    // Also verify partial settings JSON upgrades via `#[serde(default)]`
    let partial_path = tmp.path().join("partial_settings.json");
    fs::write(&partial_path, r#"{"quality":"economy","crossfade_ms":2500}"#).unwrap();
    let (partial_settings, partial_status) = load_json_or_default::<AppSettings>(&partial_path);
    assert_eq!(partial_status, JsonLoadStatus::Loaded);
    assert_eq!(partial_settings.quality, QualityPreference::Economy);
    assert_eq!(partial_settings.crossfade_ms, 2500);
    assert_eq!(partial_settings.cache_limit_mb, 2048);

    // 4. Open corrupted SQLite DB -> quarantined + hybrid playlist & SC like restored from backup!
    let recovered_storage = Storage::open(cfg).unwrap();
    assert!(recovered_storage.open_report().recovered_from_corruption);
    assert!(recovered_storage.open_report().quarantined_path.is_some());
    assert!(recovered_storage.open_report().restored_from_backup.is_some());

    // Boot DoreCore on the recovered storage and confirm UI state has restored playlist & like!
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
            storage: recovered_storage,
            credentials: CredentialStore::memory_only(None),
            media_controls: PlatformMediaControls::disabled(),
            proxy_rebuild: None,
            sc_client_id_getter: None,
            sc_client_id_invalidator: None,
            on_acknowledge_crash_report: None,
        },
        DoreCoreConfig {
            initial_settings: settings,
            settings_path: Some(settings_path),
            audio_config: AudioEngineConfig {
                headless: true,
                ..AudioEngineConfig::default()
            },
            startup_toasts: vec![(ToastKind::Error, "БД восстановлена".to_owned())],
            ..DoreCoreConfig::default()
        },
    )
    .unwrap();

    let mut app_rx = core.subscribe_app_state();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while app_rx.borrow().library.playlists.is_empty() && tokio::time::Instant::now() < deadline {
        let _ = tokio::time::timeout(Duration::from_millis(50), app_rx.changed()).await;
    }

    let state = app_rx.borrow().clone();
    assert!(
        state
            .library
            .playlists
            .iter()
            .any(|p| p.title == "Pre-Corruption Mix"),
        "restored hybrid playlist must appear in DoreCore library"
    );
    assert!(
        state
            .library
            .liked_tracks
            .iter()
            .any(|t| t.title == "Backup Survivor"),
        "restored SoundCloud like must appear in DoreCore library"
    );
    core.shutdown();
}

// ============================================================================
// Scenario 7A & 7B: Broken SoundCloud `client_id` rotation, circuit breaker isolation & Retry recovery
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn broken_soundcloud_client_id_rotates_isolates_failures_and_recovers_on_retry() {
    const STALE_ID: &str = "00000000000000000000000000000000";
    const FRESH_ID: &str = "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6";

    let break_sc_site = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_broken = Arc::clone(&break_sc_site);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let broken = Arc::clone(&srv_broken);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                let (status, content_type, body) = if target == "/" {
                    if broken.load(Ordering::Acquire) {
                        ("200 OK", "text/html", "<html><body>No scripts here!</body></html>".to_owned())
                    } else {
                        (
                            "200 OK",
                            "text/html",
                            format!(r#"<html><script src="http://{addr}/assets/app.js"></script></html>"#),
                        )
                    }
                } else if target == "/assets/app.js" {
                    (
                        "200 OK",
                        "application/javascript",
                        format!(r#"window.__sc={{client_id:"{FRESH_ID}"}};"#),
                    )
                } else if target.starts_with("/search/tracks") {
                    if target.contains(FRESH_ID) && !broken.load(Ordering::Acquire) {
                        (
                            "200 OK",
                            "application/json",
                            r#"{"collection":[{"id":505,"title":"SC Artist - Rotated Track","duration":180000,"streamable":true,"policy":"ALLOW","user":{"username":"SC Artist"}}]}"#.to_owned(),
                        )
                    } else {
                        ("401 Unauthorized", "application/json", r#"{"error":"invalid client_id"}"#.to_owned())
                    }
                } else {
                    ("404 Not Found", "text/plain", "not found".to_owned())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    // Configure NetClient with low circuit-breaker threshold (2) for deterministic testing
    let net = NetClient::new(NetClientConfig {
        circuit_breaker: CircuitBreakerConfig {
            failure_threshold: 2,
            open_cooldown: Duration::from_secs(30),
        },
        retry: RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        },
        ..NetClientConfig::default()
    })
    .unwrap();

    let storage = Storage::open_in_memory().unwrap();
    storage
        .set_provider_state("sc_client_id".to_owned(), STALE_ID.to_owned())
        .await
        .unwrap();

    let sc_cfg = SoundCloudProviderConfig {
        web_base_url: format!("http://{addr}"),
        api_base_url: format!("http://{addr}"),
        min_client_id_refresh_interval: Duration::from_secs(600),
        ..SoundCloudProviderConfig::default()
    };
    let sc = SoundCloudProvider::with_cached_client_id(
        net.clone(),
        sc_cfg,
        Some(STALE_ID.to_owned()),
    );
    let sc_arc = Arc::new(sc.clone());
    let ym_mock: Arc<dyn MusicProvider> = Arc::new(StaticSearchProvider {
        kind: ProviderKind::Yandex,
        results: vec![ym_track("ym-healthy-1", "Yandex Always Works")],
    });

    let search = Arc::new(SearchAggregator::new(
        vec![ym_mock.clone(), sc_arc.clone() as Arc<dyn MusicProvider>],
        SearchConfig::default(),
    ));

    let sc_for_get = sc.clone();
    let sc_getter: SoundCloudClientIdGetter = Arc::new(move || {
        let p = sc_for_get.clone();
        Box::pin(async move { p.cached_client_id().await })
    });
    let sc_for_inv = sc.clone();
    let sc_invalidator: SoundCloudClientIdInvalidator = Arc::new(move || {
        let p = sc_for_inv.clone();
        Box::pin(async move { p.invalidate_client_id().await })
    });

    let core = DoreCore::spawn(
        DoreCoreDependencies {
            providers: ProviderBundle {
                net: net.clone(),
                yandex_music: Some(ym_mock),
                yandex_auth: None,
                yandex_library: None,
                yandex_wave: None,
                soundcloud: Some(sc_arc as Arc<dyn MusicProvider>),
                yandex_playlist_import: None,
                sc_playlist_import: None,
                search,
            },
            storage: storage.clone(),
            credentials: CredentialStore::memory_only(None),
            media_controls: PlatformMediaControls::disabled(),
            proxy_rebuild: None,
            sc_client_id_getter: Some(sc_getter),
            sc_client_id_invalidator: Some(sc_invalidator),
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

    // --- Part A: Stale cached `client_id` auto-rotates & persists to SQLite ---
    core.send(UiCommand::Search {
        query: "Rotated Track".to_owned(),
        scope: SearchScope::Only(ProviderKind::SoundCloud),
    })
    .unwrap();

    let mut app_rx = core.subscribe_app_state();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while app_rx.borrow().search.status != LoadStatus::Ready
        && tokio::time::Instant::now() < deadline
    {
        let _ = tokio::time::timeout(Duration::from_millis(50), app_rx.changed()).await;
    }
    assert_eq!(app_rx.borrow().search.hits.len(), 1);
    assert_eq!(app_rx.borrow().search.hits[0].track.title, "Rotated Track");

    // Persisted rotated `client_id` in SQLite `PROVIDER_STATE`!
    let saved_cid = storage
        .get_provider_state("sc_client_id".to_owned())
        .await
        .unwrap();
    assert_eq!(saved_cid.as_deref(), Some(FRESH_ID));

    // --- Part B: Completely break SoundCloud page -> SC circuit breaker opens, Yandex unaffected ---
    break_sc_site.store(true, Ordering::Release);
    sc.invalidate_client_id().await;

    // Trigger 2 failed SoundCloud searches to trip SC's circuit breaker (threshold = 2)
    for n in 0..2 {
        core.send(UiCommand::Search {
            query: format!("broken-sc-{n}"),
            scope: SearchScope::All,
        })
        .unwrap();
        tokio::time::sleep(Duration::from_millis(180)).await;
    }

    // Verify Yandex results still returned even while SoundCloud failed & circuit opened!
    let last_search = app_rx.borrow().search.clone();
    assert!(
        last_search
            .hits
            .iter()
            .any(|h| h.track.title == "Yandex Always Works"),
        "Yandex search must stay completely unaffected when SoundCloud client_id breaks"
    );

    // Wait up to 3s for HealthMonitor tick to surface ProviderHealth::Degraded for SoundCloud
    let mut health_rx = core.subscribe_health();
    let h_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while !matches!(health_rx.borrow().soundcloud, ProviderHealth::Degraded(_))
        && tokio::time::Instant::now() < h_deadline
    {
        let _ = tokio::time::timeout(Duration::from_millis(100), health_rx.changed()).await;
    }
    assert!(
        matches!(health_rx.borrow().soundcloud, ProviderHealth::Degraded(_)),
        "expected SoundCloud circuit breaker degradation in ServiceHealth, got {:?}",
        health_rx.borrow().soundcloud
    );

    // --- Part C: Restore SoundCloud server & click Retry -> resets circuit + re-scrapes client_id ---
    break_sc_site.store(false, Ordering::Release);
    core.send(UiCommand::RetryProvider(ProviderKind::SoundCloud))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        core.subscribe_health().borrow().soundcloud,
        ProviderHealth::Healthy
    );

    core.send(UiCommand::Search {
        query: "Recovered".to_owned(),
        scope: SearchScope::Only(ProviderKind::SoundCloud),
    })
    .unwrap();
    let rec_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while (app_rx.borrow().search.query != "Recovered"
        || app_rx.borrow().search.status != LoadStatus::Ready)
        && tokio::time::Instant::now() < rec_deadline
    {
        let _ = tokio::time::timeout(Duration::from_millis(50), app_rx.changed()).await;
    }
    assert_eq!(app_rx.borrow().search.hits.len(), 1);
    assert_eq!(app_rx.borrow().search.hits[0].track.title, "Rotated Track");

    core.shutdown();
    server.abort();
}

// ============================================================================
// Scenario: Safe Mode & Crash Report Health Banner lifecycle
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn safe_mode_and_crash_report_health_lifecycle_and_acknowledgement() {
    let acked = Arc::new(Mutex::new(None::<PathBuf>));
    let acked_cb = Arc::clone(&acked);
    let fake_crash = PathBuf::from("C:/tmp/crash-20261130-120000.log");

    let storage = Storage::open_in_memory().unwrap();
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
            on_acknowledge_crash_report: Some(Arc::new(move |p| {
                *acked_cb.lock().unwrap() = p;
            })),
        },
        DoreCoreConfig {
            audio_config: AudioEngineConfig {
                headless: true,
                ..AudioEngineConfig::default()
            },
            safe_mode: true,
            previous_crash_report: Some(fake_crash.clone()),
            ..DoreCoreConfig::default()
        },
    )
    .unwrap();

    let mut health_rx = core.subscribe_health();
    assert!(health_rx.borrow().safe_mode);
    assert_eq!(
        health_rx.borrow().previous_crash_report.as_deref(),
        Some("C:/tmp/crash-20261130-120000.log")
    );

    // Dismiss crash report -> clears health field AND invokes persistence callback
    core.send(UiCommand::DismissCrashReport).unwrap();
    let d1 = tokio::time::Instant::now() + Duration::from_secs(2);
    while health_rx.borrow().previous_crash_report.is_some() && tokio::time::Instant::now() < d1 {
        let _ = tokio::time::timeout(Duration::from_millis(40), health_rx.changed()).await;
    }
    assert!(health_rx.borrow().previous_crash_report.is_none());
    assert_eq!(*acked.lock().unwrap(), Some(fake_crash));

    // Exit Safe Mode -> clears health.safe_mode cleanly
    core.send(UiCommand::ExitSafeMode).unwrap();
    let d2 = tokio::time::Instant::now() + Duration::from_secs(2);
    while health_rx.borrow().safe_mode && tokio::time::Instant::now() < d2 {
        let _ = tokio::time::timeout(Duration::from_millis(40), health_rx.changed()).await;
    }
    assert!(!health_rx.borrow().safe_mode);

    core.shutdown();
}
