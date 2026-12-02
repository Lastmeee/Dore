//! `MockCore` implementation of [`CoreHandle`] for Block B UI development and automated UI tests.
//!
//! Search, Yandex authentication, cloud library/playlists, and Rotor "Моя волна" execute against
//! the real Block A providers passed in [`MockCoreProviders`], while audio playback (position clock
//! and 60 Hz 32-band spectrum) is smoothly simulated in memory.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use dore_domain::{
    Album, Artist, AuthProvider, LikedSyncSnapshot, MusicProvider, Playlist, PlaylistDiff,
    PlaylistItem, PlaylistOrigin, PlaylistSummary, PlaylistTrackRef, ProviderError, ProviderKind,
    QualityPreference, RadioWaveProvider, SecretToken, TrackAvailability, TrackUri, UnifiedTrack,
    UserLibraryProvider, WaveFeedbackEvent, WaveFeedbackKind, WaveSeed, WaveSession, WaveSettings,
};
use dore_search::{
    ProviderSearchReport, ProviderSearchStatus, SearchAggregator, SearchConfig, SearchError,
    SearchScope,
};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::contract::{
    ActivePlaylistState, AppSettings, AppState, AuthStatus, CoreCommandError, CoreHandle,
    FaultSimulation, LibraryState, LoadStatus, PlaybackProgress, PlaybackStatus, ProviderHealth,
    QueueMode, RepeatMode, SPECTRUM_BAND_COUNT, ServerReachability, ServerStatusSnapshot,
    ServiceHealth, SpectrumBins, SubsystemHealth, ToastKind, ToastMessage, UiCommand, WaveState,
};

const COMMAND_CHANNEL_CAPACITY: usize = 128;
const PROGRESS_TICK_MS: u64 = 80;
const SPECTRUM_TICK_MS: u64 = 16;
const WAVE_REFILL_THRESHOLD: usize = 2;
const WAVE_CLIENT_FROM: &str = "dore-desktop-mock";

/// Callback that persists a validated Yandex OAuth token into the OS credential store.
pub type SaveTokenFn = Arc<dyn Fn(&SecretToken) -> Result<(), String> + Send + Sync>;

/// Callback that deletes the stored Yandex OAuth token from the OS credential store.
pub type DeleteTokenFn = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// Optional OS credential store hooks injected by `apps/dore-desktop`.
pub struct TokenPersistence {
    /// Persists a validated Yandex OAuth token into the OS keyring.
    pub save: SaveTokenFn,
    /// Removes the stored Yandex OAuth token from the OS keyring.
    pub delete: DeleteTokenFn,
}

/// Provider trait objects wired into [`MockCore`].
pub struct MockCoreProviders {
    /// Real or test Yandex `MusicProvider`.
    pub yandex_music: Option<Arc<dyn MusicProvider>>,
    /// Real or test Yandex `AuthProvider`.
    pub yandex_auth: Option<Arc<dyn AuthProvider>>,
    /// Real or test Yandex `UserLibraryProvider`.
    pub yandex_library: Option<Arc<dyn UserLibraryProvider>>,
    /// Real or test Yandex `RadioWaveProvider`.
    pub yandex_wave: Option<Arc<dyn RadioWaveProvider>>,
    /// Real or test SoundCloud `MusicProvider`.
    pub soundcloud: Option<Arc<dyn MusicProvider>>,
    /// Unified parallel search aggregator.
    pub search: Arc<SearchAggregator>,
    /// Optional keyring persistence callbacks.
    pub token_persistence: Option<TokenPersistence>,
    /// Whether `yandex_auth` was pre-seeded with a saved token at startup.
    pub has_initial_token: bool,
}

impl MockCoreProviders {
    /// Creates an offline/standalone provider bundle with no external network dependencies (ideal for unit tests).
    #[must_use]
    pub fn standalone() -> Self {
        Self {
            yandex_music: None,
            yandex_auth: None,
            yandex_library: None,
            yandex_wave: None,
            soundcloud: None,
            search: Arc::new(SearchAggregator::new(Vec::new(), SearchConfig::default())),
            token_persistence: None,
            has_initial_token: false,
        }
    }
}

/// Interactive mock core runtime implementing [`CoreHandle`].
pub struct MockCore {
    cmd_tx: mpsc::Sender<UiCommand>,
    app_rx: watch::Receiver<AppState>,
    wave_rx: watch::Receiver<WaveState>,
    health_rx: watch::Receiver<ServiceHealth>,
    progress_rx: watch::Receiver<PlaybackProgress>,
    spectrum_rx: watch::Receiver<SpectrumBins>,
    _actor_task: JoinHandle<()>,
}

impl MockCore {
    /// Spawns a new [`MockCore`] background actor on the current Tokio runtime.
    #[must_use]
    pub fn spawn(providers: MockCoreProviders) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);

        let initial_state = build_initial_app_state(providers.has_initial_token);
        let initial_wave = WaveState {
            seeds: vec![WaveSeed::OnYourWave],
            vibe_summary: Some("Подстраивается под ваш вкус в реальном времени".to_owned()),
            ..WaveState::default()
        };
        let initial_health = ServiceHealth {
            yandex: if providers.has_initial_token {
                ProviderHealth::Healthy
            } else {
                ProviderHealth::AuthRequired
            },
            soundcloud: ProviderHealth::Healthy,
            yandex_server: ServerStatusSnapshot {
                status: ServerReachability::Online,
                latency_ms: Some(38),
                error: None,
                checked_at_secs: Some(Utc::now().timestamp()),
            },
            soundcloud_server: ServerStatusSnapshot {
                status: ServerReachability::Online,
                latency_ms: Some(94),
                error: None,
                checked_at_secs: Some(Utc::now().timestamp()),
            },
            audio_engine: SubsystemHealth::Simulated,
            offline: false,
            safe_mode: false,
            previous_crash_report: None,
        };

        let (app_tx, app_rx) = watch::channel(initial_state.clone());
        let (wave_tx, wave_rx) = watch::channel(initial_wave.clone());
        let (health_tx, health_rx) = watch::channel(initial_health.clone());
        let (progress_tx, progress_rx) = watch::channel(PlaybackProgress::default());
        let (spectrum_tx, spectrum_rx) = watch::channel(SpectrumBins::default());

        let actor_cmd_tx = cmd_tx.clone();
        let actor_task = tokio::spawn(async move {
            let mut actor = MockCoreActor::new(
                providers,
                actor_cmd_tx,
                initial_state,
                initial_wave,
                initial_health,
                app_tx,
                wave_tx,
                health_tx,
                progress_tx,
                spectrum_tx,
            );
            actor.run(cmd_rx).await;
        });

        Self {
            cmd_tx,
            app_rx,
            wave_rx,
            health_rx,
            progress_rx,
            spectrum_rx,
            _actor_task: actor_task,
        }
    }
}

impl CoreHandle for MockCore {
    fn send(&self, cmd: UiCommand) -> Result<(), CoreCommandError> {
        self.cmd_tx
            .try_send(cmd)
            .map_err(|_| CoreCommandError::ChannelClosed)
    }

    fn subscribe_app_state(&self) -> watch::Receiver<AppState> {
        self.app_rx.clone()
    }

    fn subscribe_wave_state(&self) -> watch::Receiver<WaveState> {
        self.wave_rx.clone()
    }

    fn subscribe_health(&self) -> watch::Receiver<ServiceHealth> {
        self.health_rx.clone()
    }

    fn subscribe_progress(&self) -> watch::Receiver<PlaybackProgress> {
        self.progress_rx.clone()
    }

    fn subscribe_spectrum(&self) -> watch::Receiver<SpectrumBins> {
        self.spectrum_rx.clone()
    }
}

enum InternalEvent {
    SearchFinished {
        generation: u64,
        result: Result<dore_search::SearchResponse, SearchError>,
    },
    AuthFinished {
        token_to_save: Option<SecretToken>,
        result: Result<dore_domain::AccountInfo, ProviderError>,
    },
    LibraryFinished {
        likes: Result<Vec<UnifiedTrack>, ProviderError>,
        playlists: Result<Vec<PlaylistSummary>, ProviderError>,
    },
    PlaylistLoaded {
        playlist_id: String,
        result: Result<Playlist, ProviderError>,
    },
    WaveStarted {
        seeds: Vec<WaveSeed>,
        settings: WaveSettings,
        result: Result<WaveSession, ProviderError>,
    },
    WaveBatchLoaded {
        result: Result<dore_domain::WaveBatch, ProviderError>,
    },
    LikeSynced {
        uri: TrackUri,
        liked: bool,
        result: Result<u64, ProviderError>,
    },
    CloudPlaylistMutated {
        playlist_id: String,
        result: Result<u64, ProviderError>,
    },
}

struct MockCoreActor {
    providers: MockCoreProviders,
    self_cmd_tx: mpsc::Sender<UiCommand>,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
    internal_rx: mpsc::UnboundedReceiver<InternalEvent>,

    app: AppState,
    wave: WaveState,
    health: ServiceHealth,
    progress: PlaybackProgress,
    spectrum: SpectrumBins,

    app_tx: watch::Sender<AppState>,
    wave_tx: watch::Sender<WaveState>,
    health_tx: watch::Sender<ServiceHealth>,
    progress_tx: watch::Sender<PlaybackProgress>,
    spectrum_tx: watch::Sender<SpectrumBins>,

    hybrid_playlists: HashMap<String, Playlist>,
    cloud_playlists_cache: HashMap<String, Playlist>,
    local_sc_likes: Vec<UnifiedTrack>,
    cloud_ym_likes: Vec<UnifiedTrack>,
    active_wave_session: Option<WaveSession>,
    wave_batch_in_flight: bool,
    wave_track_batches: HashMap<TrackUri, String>,

    window_visible: bool,
    search_generation: u64,
    next_toast_id: u64,
    next_hybrid_seq: u64,
    synth_phase: f32,
}

impl MockCoreActor {
    #[allow(clippy::too_many_arguments)]
    fn new(
        providers: MockCoreProviders,
        self_cmd_tx: mpsc::Sender<UiCommand>,
        mut initial_state: AppState,
        initial_wave: WaveState,
        initial_health: ServiceHealth,
        app_tx: watch::Sender<AppState>,
        wave_tx: watch::Sender<WaveState>,
        health_tx: watch::Sender<ServiceHealth>,
        progress_tx: watch::Sender<PlaybackProgress>,
        spectrum_tx: watch::Sender<SpectrumBins>,
    ) -> Self {
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        let seeded_hybrids = build_seed_hybrid_playlists();
        let mut hybrid_playlists = HashMap::new();
        for pl in seeded_hybrids {
            hybrid_playlists.insert(pl.summary.id.clone(), pl);
        }

        let seed_sc_likes = build_seed_sc_likes();
        for track in &seed_sc_likes {
            initial_state.library.liked_uris.insert(track.uri.clone());
        }
        initial_state.library.liked_tracks = seed_sc_likes.clone();
        initial_state.library.recent_tracks = build_seed_demo_tracks();
        initial_state.library.playlists = collect_playlist_summaries(&hybrid_playlists, &[]);
        initial_state.library.playlists_status = LoadStatus::Ready;
        initial_state.library.likes_status = if providers.has_initial_token {
            LoadStatus::Loading
        } else {
            LoadStatus::Ready
        };

        let _ = app_tx.send(initial_state.clone());

        Self {
            providers,
            self_cmd_tx,
            internal_tx,
            internal_rx,
            app: initial_state,
            wave: initial_wave,
            health: initial_health,
            progress: PlaybackProgress::default(),
            spectrum: SpectrumBins::default(),
            app_tx,
            wave_tx,
            health_tx,
            progress_tx,
            spectrum_tx,
            hybrid_playlists,
            cloud_playlists_cache: HashMap::new(),
            local_sc_likes: seed_sc_likes,
            cloud_ym_likes: Vec::new(),
            active_wave_session: None,
            wave_batch_in_flight: false,
            wave_track_batches: HashMap::new(),
            window_visible: true,
            search_generation: 0,
            next_toast_id: 1,
            next_hybrid_seq: 3,
            synth_phase: 0.0,
        }
    }

    async fn run(&mut self, mut cmd_rx: mpsc::Receiver<UiCommand>) {
        if self.providers.has_initial_token {
            self.handle_validate_session();
        }

        let mut progress_interval = tokio::time::interval(Duration::from_millis(PROGRESS_TICK_MS));
        progress_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut spectrum_interval = tokio::time::interval(Duration::from_millis(SPECTRUM_TICK_MS));
        spectrum_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                maybe_cmd = cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(cmd) => self.handle_command(cmd),
                        None => break,
                    }
                }
                maybe_ev = self.internal_rx.recv() => {
                    if let Some(ev) = maybe_ev {
                        self.handle_internal_event(ev);
                    }
                }
                _ = progress_interval.tick() => {
                    self.tick_progress();
                }
                _ = spectrum_interval.tick() => {
                    self.tick_spectrum();
                }
            }
        }
    }

    fn publish_app(&self) {
        let _ = self.app_tx.send(self.app.clone());
    }

    fn publish_wave(&self) {
        let _ = self.wave_tx.send(self.wave.clone());
    }

    fn publish_health(&self) {
        let _ = self.health_tx.send(self.health.clone());
    }

    fn publish_progress(&self) {
        let _ = self.progress_tx.send(self.progress);
    }

    fn publish_spectrum(&self) {
        let _ = self.spectrum_tx.send(self.spectrum);
    }

    fn push_toast(&mut self, kind: ToastKind, message: impl Into<String>) {
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.saturating_add(1);
        self.app.toasts.push(ToastMessage {
            id,
            kind,
            message: message.into(),
        });
        if self.app.toasts.len() > 4 {
            let overflow = self.app.toasts.len() - 4;
            self.app.toasts.drain(0..overflow);
        }
    }

    fn handle_command(&mut self, cmd: UiCommand) {
        match cmd {
            UiCommand::PlayTrack {
                track,
                context_queue,
                start_index,
            } => self.cmd_play_track(track, context_queue, start_index),
            UiCommand::PlayQueueIndex(idx) => self.cmd_play_queue_index(idx, false),
            UiCommand::TogglePlayPause => self.cmd_toggle_play_pause(),
            UiCommand::Pause => {
                if self.app.playback == PlaybackStatus::Playing {
                    self.app.playback = PlaybackStatus::Paused;
                    self.progress.is_playing = false;
                    self.publish_app();
                    self.publish_progress();
                }
            }
            UiCommand::Resume => {
                if self.app.current_track.is_some() {
                    self.app.playback = PlaybackStatus::Playing;
                    self.progress.is_playing = true;
                    self.publish_app();
                    self.publish_progress();
                }
            }
            UiCommand::NextTrack => self.cmd_next_track(true),
            UiCommand::PreviousTrack => self.cmd_previous_track(),
            UiCommand::Seek(pos) => {
                let target_ms = u64::try_from(pos.as_millis()).unwrap_or(u64::MAX);
                self.progress.position_ms = target_ms.min(self.progress.duration_ms);
                self.publish_progress();
            }
            UiCommand::SetVolume(vol) => {
                self.app.volume = vol.clamp(0.0, 1.0);
                if self.app.volume > 0.0 {
                    self.app.muted = false;
                }
                self.publish_app();
            }
            UiCommand::ToggleMute => {
                self.app.muted = !self.app.muted;
                self.publish_app();
            }
            UiCommand::SetRepeatMode(mode) => {
                self.app.repeat_mode = mode;
                self.publish_app();
            }
            UiCommand::ToggleShuffle => {
                self.app.shuffle = !self.app.shuffle;
                self.publish_app();
            }
            UiCommand::AddToQueueNext(track) => {
                let insert_at = self
                    .app
                    .queue
                    .current_index
                    .map_or(0, |idx| (idx + 1).min(self.app.queue.items.len()));
                let title = track.title.clone();
                self.app.queue.items.insert(insert_at, track);
                self.push_toast(ToastKind::Info, format!("«{title}» сыграет следующим"));
                self.publish_app();
            }
            UiCommand::AddToQueueEnd(track) => {
                let title = track.title.clone();
                self.app.queue.items.push(track);
                self.push_toast(ToastKind::Info, format!("«{title}» добавлен в очередь"));
                self.publish_app();
            }
            UiCommand::RemoveFromQueue(idx) => {
                if idx < self.app.queue.items.len() {
                    self.app.queue.items.remove(idx);
                    if let Some(cur) = self.app.queue.current_index {
                        if idx < cur {
                            self.app.queue.current_index = Some(cur - 1);
                        } else if idx == cur {
                            if self.app.queue.items.is_empty() {
                                self.app.queue.current_index = None;
                                self.app.current_track = None;
                                self.app.playback = PlaybackStatus::Idle;
                                self.progress = PlaybackProgress::default();
                                self.publish_progress();
                            } else {
                                let next_idx = cur.min(self.app.queue.items.len() - 1);
                                self.cmd_play_queue_index(next_idx, false);
                                return;
                            }
                        }
                    }
                    self.publish_app();
                }
            }
            UiCommand::ReorderQueue { from, to } => {
                let len = self.app.queue.items.len();
                if from < len && to < len && from != to {
                    let item = self.app.queue.items.remove(from);
                    self.app.queue.items.insert(to, item);
                    if let Some(cur) = self.app.queue.current_index {
                        self.app.queue.current_index = Some(adjust_index_after_move(cur, from, to));
                    }
                    self.publish_app();
                }
            }
            UiCommand::ClearQueue => {
                if let Some(track) = self.app.current_track.clone() {
                    self.app.queue.items = vec![track];
                    self.app.queue.current_index = Some(0);
                } else {
                    self.app.queue.items.clear();
                    self.app.queue.current_index = None;
                }
                self.app.queue.mode = QueueMode::Standard;
                self.wave.active = false;
                self.wave.upcoming_count = 0;
                self.publish_wave();
                self.publish_app();
            }
            UiCommand::StartWave { seeds, settings } => self.cmd_start_wave(seeds, settings),
            UiCommand::StartDemoWave { settings } => self.cmd_start_demo_wave(settings),
            UiCommand::StopWave => {
                self.wave.active = false;
                self.wave.demo_mode = false;
                self.wave.status = LoadStatus::Idle;
                self.app.queue.mode = QueueMode::Standard;
                self.publish_wave();
                self.publish_app();
            }
            UiCommand::UpdateWaveSettings(settings) => {
                self.wave.settings = settings.clone();
                self.wave.vibe_summary = Some(describe_wave_settings(&settings));
                let was_active = self.wave.active;
                let was_demo = self.wave.demo_mode;
                let seeds = self.wave.seeds.clone();
                self.publish_wave();
                if was_active {
                    if was_demo {
                        self.cmd_start_demo_wave(settings);
                    } else {
                        self.cmd_start_wave(seeds, settings);
                    }
                }
            }
            UiCommand::WaveDislikeCurrent => self.cmd_wave_dislike_current(),
            UiCommand::WaveLoadMore => self.request_more_wave_tracks(),
            UiCommand::Search { query, scope } => self.cmd_search(query, scope),
            UiCommand::CancelSearch => {
                self.providers.search.cancel_active();
                self.search_generation = self.search_generation.saturating_add(1);
                if self.app.search.status == LoadStatus::Loading {
                    self.app.search.status = LoadStatus::Idle;
                    self.publish_app();
                }
            }
            UiCommand::ClearSearch => {
                self.providers.search.cancel_active();
                self.search_generation = self.search_generation.saturating_add(1);
                self.app.search.query.clear();
                self.app.search.hits.clear();
                self.app.search.providers.clear();
                self.app.search.status = LoadStatus::Idle;
                self.publish_app();
            }
            UiCommand::LoginWithToken(token) => self.cmd_login_with_token(token),
            UiCommand::ValidateSession => self.handle_validate_session(),
            UiCommand::Logout => self.cmd_logout(),
            UiCommand::RefreshLibrary => self.cmd_refresh_library(),
            UiCommand::ToggleLike(track) => self.cmd_toggle_like(track),
            UiCommand::OpenPlaylist(playlist_id) => self.cmd_open_playlist(playlist_id),
            UiCommand::CreateHybridPlaylist { title, description } => {
                self.cmd_create_hybrid_playlist(title, description);
            }
            UiCommand::CloneCloudToHybrid { playlist_id } => {
                self.cmd_clone_cloud_to_hybrid(&playlist_id);
            }
            UiCommand::DeleteHybridPlaylist { playlist_id } => {
                self.cmd_delete_hybrid_playlist(&playlist_id);
            }
            UiCommand::AddTrackToPlaylist { playlist_id, track } => {
                self.cmd_add_track_to_playlist(&playlist_id, track);
            }
            UiCommand::RemoveTrackFromPlaylist { playlist_id, index } => {
                self.cmd_remove_track_from_playlist(&playlist_id, index);
            }
            UiCommand::ReorderPlaylistTrack {
                playlist_id,
                from,
                to,
            } => {
                self.cmd_reorder_playlist_track(&playlist_id, from, to);
            }
            UiCommand::GenerateStressPlaylist { count } => {
                self.cmd_generate_stress_playlist(count);
            }
            UiCommand::ImportPlaylistByUrl { url, custom_title } => {
                let provider = crate::contract::detect_playlist_url_provider(&url);
                if provider.is_none() {
                    self.app.library.playlist_import_status = LoadStatus::Error(
                        "Поддерживаются ссылки на плейлисты Яндекс Музыки и SoundCloud".to_owned(),
                    );
                    self.push_toast(
                        ToastKind::Error,
                        "Поддерживаются ссылки на плейлисты Яндекс Музыки и SoundCloud",
                    );
                } else {
                    let title = custom_title
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Импортированный плейлист (Mock)");
                    self.cmd_create_hybrid_playlist(
                        title.to_owned(),
                        Some(format!("Источник: {}", url.trim())),
                    );
                    self.app.library.playlist_import_status = LoadStatus::Ready;
                }
                self.publish_app();
            }
            UiCommand::ImportLocalFiles { paths } => {
                for p in paths {
                    let stem = p
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Локальный трек")
                        .to_owned();
                    if let Ok(uri) = TrackUri::local(format!("mock-{}", self.app.library.local_tracks.len() + 1)) {
                        self.app.library.local_tracks.push(UnifiedTrack {
                            uri,
                            title: stem,
                            artists: vec![Artist::named("Локальный файл")],
                            album: None,
                            duration_ms: 180_000,
                            artwork_url: None,
                            isrc: None,
                            explicit: false,
                            popularity: None,
                            availability: TrackAvailability::Available,
                            loudness: None,
                        });
                    }
                }
                self.push_toast(ToastKind::Success, "Локальные треки добавлены (Mock)");
                self.publish_app();
            }
            UiCommand::RemoveLocalTrack(uri) => {
                self.app.library.local_tracks.retain(|t| t.uri != uri);
                self.push_toast(ToastKind::Info, "Локальный трек удалён");
                self.publish_app();
            }
            UiCommand::DownloadTrackOffline(track) => {
                let uri = track.uri.clone();
                if self.app.library.offline_uris.insert(uri) {
                    self.app.library.offline_tracks.insert(0, track);
                    self.app.library.offline_total_bytes =
                        self.app.library.offline_total_bytes.saturating_add(4_200_000);
                    self.push_toast(ToastKind::Success, "Трек сохранён офлайн (Mock)");
                    self.publish_app();
                }
            }
            UiCommand::DownloadPlaylistOffline(playlist_id) => {
                if let Some(pl) = self.hybrid_playlists.get(&playlist_id).cloned() {
                    let mut added = 0usize;
                    for item in pl.items {
                        if self.app.library.offline_uris.insert(item.track.uri.clone()) {
                            self.app.library.offline_tracks.insert(0, item.track);
                            self.app.library.offline_total_bytes =
                                self.app.library.offline_total_bytes.saturating_add(4_200_000);
                            added = added.saturating_add(1);
                        }
                    }
                    self.push_toast(
                        ToastKind::Success,
                        format!("Скачано офлайн: {added} треков (Mock)"),
                    );
                    self.publish_app();
                }
            }
            UiCommand::RemoveOfflineTrack(uri) => {
                if self.app.library.offline_uris.remove(&uri) {
                    self.app.library.offline_tracks.retain(|t| t.uri != uri);
                    self.app.library.offline_total_bytes =
                        self.app.library.offline_total_bytes.saturating_sub(4_200_000);
                    self.push_toast(ToastKind::Info, "Офлайн-загрузка удалена");
                    self.publish_app();
                }
            }
            UiCommand::ClearAllOfflineDownloads => {
                self.app.library.offline_uris.clear();
                self.app.library.offline_tracks.clear();
                self.app.library.offline_total_bytes = 0;
                self.push_toast(ToastKind::Info, "Все офлайн-загрузки удалены");
                self.publish_app();
            }
            UiCommand::UpdateSettings(settings) => {
                self.app.settings = settings;
                self.push_toast(ToastKind::Success, "Настройки сохранены");
                self.publish_app();
            }
            UiCommand::ClearAudioCache => {
                self.app.settings.cache_used_mb = 0;
                self.push_toast(ToastKind::Success, "Аудио-кеш очищен");
                self.publish_app();
            }
            UiCommand::SetWindowVisible(visible) => {
                self.window_visible = visible;
                if !visible {
                    self.spectrum = SpectrumBins::default();
                    self.publish_spectrum();
                }
            }
            UiCommand::DismissToast(id) => {
                self.app.toasts.retain(|t| t.id != id);
                self.publish_app();
            }
            UiCommand::RetryProvider(kind) => self.cmd_retry_provider(kind),
            UiCommand::DismissCrashReport => {
                self.health.previous_crash_report = None;
                self.publish_health();
            }
            UiCommand::ExitSafeMode => {
                self.health.safe_mode = false;
                self.publish_health();
            }
            UiCommand::CheckServerHealth => {
                self.recompute_health();
                self.publish_health();
            }
            UiCommand::SetFaultSimulation(sim) => self.cmd_set_fault_simulation(sim),
        }
    }

    fn cmd_play_track(
        &mut self,
        track: UnifiedTrack,
        context_queue: Vec<UnifiedTrack>,
        start_index: Option<usize>,
    ) {
        if let TrackAvailability::Unavailable(reason) = track.availability {
            self.push_toast(
                ToastKind::Error,
                format!("Трек «{}» недоступен: {reason}", track.title),
            );
            self.publish_app();
            return;
        }

        self.wave.active = false;
        self.wave.demo_mode = false;
        self.app.queue.mode = QueueMode::Standard;

        if context_queue.is_empty() {
            self.app.queue.items = vec![track.clone()];
            self.app.queue.current_index = Some(0);
        } else {
            let idx = start_index
                .filter(|&i| i < context_queue.len())
                .or_else(|| context_queue.iter().position(|t| t.uri == track.uri))
                .unwrap_or(0);
            self.app.queue.items = context_queue;
            self.app.queue.current_index = Some(idx);
        }

        self.start_playing_track(track);
        self.publish_wave();
    }

    fn cmd_play_queue_index(&mut self, idx: usize, skip_feedback_previous: bool) {
        if skip_feedback_previous {
            self.send_wave_feedback_for_current(false);
        }
        let Some(track) = self.app.queue.items.get(idx).cloned() else {
            return;
        };
        self.app.queue.current_index = Some(idx);
        self.start_playing_track(track);
        self.update_wave_upcoming_count();
    }

    fn start_playing_track(&mut self, track: UnifiedTrack) {
        let duration_ms = track.duration_ms.max(15_000);
        self.app.active_codec_label = Some(codec_label_for_track(
            &track,
            &self.app.settings,
            &self.app.auth,
        ));
        self.app.current_track = Some(track.clone());
        self.app.playback = PlaybackStatus::Playing;
        self.record_recent_track(track.clone());

        self.progress = PlaybackProgress {
            position_ms: 0,
            duration_ms,
            buffered_ratio: 0.35,
            is_playing: true,
        };

        if self.wave.active && !self.wave.demo_mode {
            let batch_id = self
                .wave_track_batches
                .get(&track.uri)
                .cloned()
                .or_else(|| self.wave.current_batch_id.clone())
                .unwrap_or_default();
            self.dispatch_wave_feedback(WaveFeedbackKind::TrackStarted {
                track_id: track.native_id().to_owned(),
                batch_id,
            });
        }

        self.publish_app();
        self.publish_progress();
    }

    fn record_recent_track(&mut self, track: UnifiedTrack) {
        self.app
            .library
            .recent_tracks
            .retain(|t| t.uri != track.uri);
        self.app.library.recent_tracks.insert(0, track);
        if self.app.library.recent_tracks.len() > 24 {
            self.app.library.recent_tracks.truncate(24);
        }
    }

    fn cmd_toggle_play_pause(&mut self) {
        match self.app.playback {
            PlaybackStatus::Playing => {
                self.app.playback = PlaybackStatus::Paused;
                self.progress.is_playing = false;
                self.publish_app();
                self.publish_progress();
            }
            PlaybackStatus::Paused => {
                self.app.playback = PlaybackStatus::Playing;
                self.progress.is_playing = true;
                self.publish_app();
                self.publish_progress();
            }
            PlaybackStatus::Idle | PlaybackStatus::Error(_) => {
                if let Some(first) = self.app.queue.items.first().cloned() {
                    self.app.queue.current_index = Some(0);
                    self.start_playing_track(first);
                } else if let Some(recent) = self.app.library.recent_tracks.first().cloned() {
                    self.cmd_play_track(recent, self.app.library.recent_tracks.clone(), Some(0));
                }
            }
            PlaybackStatus::Loading | PlaybackStatus::Buffering => {}
        }
    }

    fn cmd_next_track(&mut self, user_skipped: bool) {
        if self.app.queue.items.is_empty() {
            return;
        }
        if self.wave.active {
            self.send_wave_feedback_for_current(!user_skipped);
        }

        let len = self.app.queue.items.len();
        let current = self.app.queue.current_index.unwrap_or(0);

        if !user_skipped && self.app.repeat_mode == RepeatMode::One {
            self.progress.position_ms = 0;
            self.publish_progress();
            return;
        }

        let next_idx = if self.app.shuffle && len > 1 && !self.wave.active {
            (current + 3) % len
        } else if current + 1 < len {
            current + 1
        } else if self.app.repeat_mode == RepeatMode::All || self.wave.demo_mode {
            0
        } else {
            self.app.playback = PlaybackStatus::Paused;
            self.progress.is_playing = false;
            self.progress.position_ms = self.progress.duration_ms;
            self.publish_app();
            self.publish_progress();
            return;
        };

        self.cmd_play_queue_index(next_idx, false);
    }

    fn cmd_previous_track(&mut self) {
        if self.progress.position_ms > 3_500 {
            self.progress.position_ms = 0;
            self.publish_progress();
            return;
        }
        let Some(cur) = self.app.queue.current_index else {
            return;
        };
        if cur > 0 {
            self.cmd_play_queue_index(cur - 1, false);
        } else {
            self.progress.position_ms = 0;
            self.publish_progress();
        }
    }

    fn cmd_start_wave(&mut self, seeds: Vec<WaveSeed>, settings: WaveSettings) {
        let effective_seeds = if seeds.is_empty() {
            vec![WaveSeed::OnYourWave]
        } else {
            seeds
        };
        self.wave.seeds = effective_seeds.clone();
        self.wave.settings = settings.clone();
        self.wave.vibe_summary = Some(describe_wave_settings(&settings));

        if self.app.fault_simulation == FaultSimulation::Offline {
            self.wave.status = LoadStatus::Error("Нет подключения к сети".to_owned());
            self.publish_wave();
            return;
        }

        if self.app.fault_simulation == FaultSimulation::YandexAuthRequired
            || !self.app.auth.is_authenticated()
        {
            self.wave.active = false;
            self.wave.demo_mode = false;
            self.wave.status = LoadStatus::AuthRequired;
            self.push_toast(
                ToastKind::Info,
                "Войдите в Яндекс для «Моей волны» или запустите демо-волну",
            );
            self.publish_wave();
            self.publish_app();
            return;
        }

        if self.app.fault_simulation == FaultSimulation::YandexDegraded {
            self.wave.status =
                LoadStatus::Error("Сервис «Моя волна» временно недоступен".to_owned());
            self.publish_wave();
            return;
        }

        let Some(wave_provider) = self.providers.yandex_wave.clone() else {
            self.cmd_start_demo_wave(settings);
            return;
        };

        self.wave.status = LoadStatus::Loading;
        self.wave.demo_mode = false;
        self.publish_wave();

        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let result = wave_provider.start_wave(&effective_seeds, &settings).await;
            let _ = tx.send(InternalEvent::WaveStarted {
                seeds: effective_seeds,
                settings,
                result,
            });
        });
    }

    fn cmd_start_demo_wave(&mut self, settings: WaveSettings) {
        let demo_tracks = build_seed_demo_tracks();
        self.wave.active = true;
        self.wave.demo_mode = true;
        self.wave.status = LoadStatus::Ready;
        self.wave.settings = settings.clone();
        self.wave.session_id = Some("demo-wave-session".to_owned());
        self.wave.current_batch_id = Some("demo-batch-1".to_owned());
        self.wave.vibe_summary = Some(format!(
            "Демо-волна · {}",
            describe_wave_settings(&settings)
        ));
        self.wave.last_feedback = Some("radioStarted (demo)".to_owned());
        self.app.queue.mode = QueueMode::MyWave;
        self.app.queue.items = demo_tracks;
        self.app.queue.current_index = Some(0);

        if let Some(first) = self.app.queue.items.first().cloned() {
            self.start_playing_track(first);
        }
        self.update_wave_upcoming_count();
        self.push_toast(ToastKind::Success, "Демо-режим «Моей волны» запущен");
        self.publish_wave();
        self.publish_app();
    }

    fn cmd_wave_dislike_current(&mut self) {
        if !self.wave.active {
            return;
        }
        if !self.wave.demo_mode
            && let Some(track) = self.app.current_track.clone()
        {
            let batch_id = self
                .wave_track_batches
                .get(&track.uri)
                .cloned()
                .or_else(|| self.wave.current_batch_id.clone())
                .unwrap_or_default();
            self.dispatch_wave_feedback(WaveFeedbackKind::Dislike {
                track_id: track.native_id().to_owned(),
                batch_id,
            });
        } else {
            self.wave.last_feedback = Some("dislike (demo)".to_owned());
            self.publish_wave();
        }
        self.push_toast(ToastKind::Info, "Учли дизлайк — подбираем другой трек");
        self.cmd_next_track(true);
    }

    fn update_wave_upcoming_count(&mut self) {
        if !self.wave.active {
            self.wave.upcoming_count = 0;
            self.publish_wave();
            return;
        }
        let remaining = match self.app.queue.current_index {
            Some(cur) => self.app.queue.items.len().saturating_sub(cur + 1),
            None => self.app.queue.items.len(),
        };
        self.wave.upcoming_count = remaining;
        self.publish_wave();

        if remaining <= WAVE_REFILL_THRESHOLD && !self.wave.demo_mode {
            self.request_more_wave_tracks();
        }
    }

    fn request_more_wave_tracks(&mut self) {
        if self.wave_batch_in_flight || self.wave.demo_mode {
            return;
        }
        let (Some(wave_provider), Some(session)) = (
            self.providers.yandex_wave.clone(),
            self.active_wave_session.clone(),
        ) else {
            return;
        };

        let recent: Vec<String> = self
            .app
            .queue
            .items
            .iter()
            .rev()
            .take(10)
            .map(|t| t.native_id().to_owned())
            .collect();

        self.wave_batch_in_flight = true;
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let result = wave_provider.next_batch(&session, &recent).await;
            let _ = tx.send(InternalEvent::WaveBatchLoaded { result });
        });
    }

    fn send_wave_feedback_for_current(&mut self, finished: bool) {
        if !self.wave.active || self.wave.demo_mode {
            return;
        }
        let Some(track) = self.app.current_track.clone() else {
            return;
        };
        let batch_id = self
            .wave_track_batches
            .get(&track.uri)
            .cloned()
            .or_else(|| self.wave.current_batch_id.clone())
            .unwrap_or_default();
        let total_played = Duration::from_millis(self.progress.position_ms);
        let kind = if finished {
            WaveFeedbackKind::TrackFinished {
                track_id: track.native_id().to_owned(),
                batch_id,
                total_played,
            }
        } else {
            WaveFeedbackKind::Skip {
                track_id: track.native_id().to_owned(),
                batch_id,
                total_played,
            }
        };
        self.dispatch_wave_feedback(kind);
    }

    fn dispatch_wave_feedback(&mut self, kind: WaveFeedbackKind) {
        let label = match &kind {
            WaveFeedbackKind::RadioStarted => "radioStarted",
            WaveFeedbackKind::TrackStarted { .. } => "trackStarted",
            WaveFeedbackKind::TrackFinished { .. } => "trackFinished",
            WaveFeedbackKind::Skip { .. } => "skip",
            WaveFeedbackKind::Like { .. } => "like",
            WaveFeedbackKind::Dislike { .. } => "dislike",
        };
        self.wave.last_feedback = Some(label.to_owned());
        self.publish_wave();

        let (Some(wave_provider), Some(session)) = (
            self.providers.yandex_wave.clone(),
            self.active_wave_session.clone(),
        ) else {
            return;
        };

        let event = WaveFeedbackEvent {
            timestamp: Utc::now(),
            from: WAVE_CLIENT_FROM.to_owned(),
            kind,
        };
        tokio::spawn(async move {
            if let Err(err) = wave_provider.send_feedback(&session, event).await {
                tracing::warn!(error = %err, "failed to send Rotor feedback (non-blocking)");
            }
        });
    }

    fn cmd_search(&mut self, query: String, scope: SearchScope) {
        let trimmed = query.trim().to_owned();
        self.app.search.query = query;
        self.app.search.scope = scope;

        if trimmed.is_empty() {
            self.providers.search.cancel_active();
            self.app.search.hits.clear();
            self.app.search.providers.clear();
            self.app.search.status = LoadStatus::Idle;
            self.publish_app();
            return;
        }

        if self.app.fault_simulation == FaultSimulation::Offline {
            self.app.search.hits.clear();
            self.app.search.providers = vec![
                ProviderSearchReport {
                    provider: ProviderKind::Yandex,
                    status: ProviderSearchStatus::Degraded(ProviderError::Network(
                        "нет сети".to_owned(),
                    )),
                    elapsed: Duration::ZERO,
                },
                ProviderSearchReport {
                    provider: ProviderKind::SoundCloud,
                    status: ProviderSearchStatus::Degraded(ProviderError::Network(
                        "нет сети".to_owned(),
                    )),
                    elapsed: Duration::ZERO,
                },
            ];
            self.app.search.status =
                LoadStatus::Error("Нет подключения к сети. Проверьте соединение.".to_owned());
            self.publish_app();
            return;
        }

        self.search_generation = self.search_generation.saturating_add(1);
        let generation = self.search_generation;
        self.app.search.status = LoadStatus::Loading;
        self.publish_app();

        let aggregator = Arc::clone(&self.providers.search);
        let sim = self.app.fault_simulation;
        let tx = self.internal_tx.clone();

        tokio::spawn(async move {
            let effective_scope = match (sim, scope) {
                (FaultSimulation::SoundCloudDegraded, SearchScope::All) => {
                    SearchScope::Only(ProviderKind::Yandex)
                }
                (
                    FaultSimulation::YandexDegraded | FaultSimulation::YandexAuthRequired,
                    SearchScope::All,
                ) => SearchScope::Only(ProviderKind::SoundCloud),
                _ => scope,
            };

            let mut result = aggregator.search_latest(&trimmed, effective_scope).await;
            if let Ok(ref mut resp) = result {
                resp.scope = scope;
                apply_search_fault_overlay(resp, sim, scope);
            }

            let _ = tx.send(InternalEvent::SearchFinished { generation, result });
        });
    }

    fn cmd_login_with_token(&mut self, token: SecretToken) {
        if self.app.fault_simulation == FaultSimulation::Offline {
            self.push_toast(ToastKind::Error, "Нет сети — вход невозможен");
            self.publish_app();
            return;
        }

        let Some(auth) = self.providers.yandex_auth.clone() else {
            self.push_toast(
                ToastKind::Error,
                "Провайдер авторизации Яндекса не подключён",
            );
            self.publish_app();
            return;
        };

        self.app.auth = AuthStatus::Checking;
        self.publish_app();

        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let result = auth.set_token(token.clone()).await;
            let _ = tx.send(InternalEvent::AuthFinished {
                token_to_save: Some(token),
                result,
            });
        });
    }

    fn handle_validate_session(&mut self) {
        let Some(auth) = self.providers.yandex_auth.clone() else {
            self.app.auth = AuthStatus::SignedOut;
            self.publish_app();
            return;
        };

        self.app.auth = AuthStatus::Checking;
        self.publish_app();

        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let result = auth.validate_token().await;
            let _ = tx.send(InternalEvent::AuthFinished {
                token_to_save: None,
                result,
            });
        });
    }

    fn cmd_logout(&mut self) {
        if let Some(auth) = self.providers.yandex_auth.clone() {
            tokio::spawn(async move {
                let _ = auth.logout().await;
            });
        }
        if let Some(persistence) = &self.providers.token_persistence
            && let Err(err) = (persistence.delete)()
        {
            tracing::warn!(error = %err, "failed to remove token from keyring");
        }

        self.app.auth = AuthStatus::SignedOut;
        self.health.yandex = ProviderHealth::AuthRequired;
        self.cloud_ym_likes.clear();
        self.cloud_playlists_cache.clear();
        self.active_wave_session = None;
        if !self.wave.demo_mode {
            self.wave.active = false;
            self.wave.status = LoadStatus::AuthRequired;
        }
        self.rebuild_library_views();
        self.push_toast(ToastKind::Info, "Вы вышли из аккаунта Яндекс Музыки");
        self.publish_wave();
        self.publish_health();
        self.publish_app();
    }

    fn cmd_refresh_library(&mut self) {
        if self.app.fault_simulation == FaultSimulation::Offline {
            self.app.library.likes_status = LoadStatus::Error("Нет подключения к сети".to_owned());
            self.app.library.playlists_status =
                LoadStatus::Error("Нет подключения к сети".to_owned());
            self.publish_app();
            return;
        }

        if self.app.fault_simulation == FaultSimulation::YandexAuthRequired
            || !self.app.auth.is_authenticated()
        {
            self.app.library.likes_status = LoadStatus::Ready;
            self.app.library.playlists_status = LoadStatus::Ready;
            self.rebuild_library_views();
            self.publish_app();
            return;
        }

        if self.app.fault_simulation == FaultSimulation::YandexDegraded {
            self.app.library.likes_status =
                LoadStatus::Error("Яндекс Музыка временно не отвечает".to_owned());
            self.publish_app();
            return;
        }

        let (Some(lib), Some(music)) = (
            self.providers.yandex_library.clone(),
            self.providers.yandex_music.clone(),
        ) else {
            self.rebuild_library_views();
            self.publish_app();
            return;
        };

        self.app.library.likes_status = LoadStatus::Loading;
        self.app.library.playlists_status = LoadStatus::Loading;
        self.publish_app();

        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let likes = async {
                let snapshot = lib.fetch_liked_tracks(None).await?;
                match snapshot {
                    LikedSyncSnapshot::Unchanged { .. } => Ok(Vec::new()),
                    LikedSyncSnapshot::Updated { entries, .. } => {
                        let mut hydrated = Vec::new();
                        let ids: Vec<String> =
                            entries.into_iter().take(150).map(|e| e.native_id).collect();
                        for chunk in ids.chunks(50) {
                            let batch = music.get_tracks(chunk).await?;
                            hydrated.extend(batch);
                        }
                        Ok(hydrated)
                    }
                }
            }
            .await;

            let playlists = lib.fetch_user_playlists().await.map(|remotes| {
                remotes
                    .into_iter()
                    .map(|r| PlaylistSummary {
                        id: format!("yandex:{}", r.playlist_kind),
                        origin: PlaylistOrigin::YandexCloud,
                        remote_kind: Some(r.playlist_kind),
                        remote_revision: Some(r.revision),
                        title: r.title,
                        description: r.description,
                        cover_url: r.cover_url,
                        track_count: r.track_count,
                        updated_at: r.updated_at.unwrap_or_else(Utc::now),
                    })
                    .collect()
            });

            let _ = tx.send(InternalEvent::LibraryFinished { likes, playlists });
        });
    }

    fn cmd_toggle_like(&mut self, track: UnifiedTrack) {
        let now_liked = !self.app.library.liked_uris.contains(&track.uri);
        if now_liked {
            self.app.library.liked_uris.insert(track.uri.clone());
            match track.provider() {
                ProviderKind::SoundCloud | ProviderKind::Local => {
                    self.local_sc_likes.retain(|t| t.uri != track.uri);
                    self.local_sc_likes.insert(0, track.clone());
                }
                ProviderKind::Yandex => {
                    self.cloud_ym_likes.retain(|t| t.uri != track.uri);
                    self.cloud_ym_likes.insert(0, track.clone());
                }
            }
        } else {
            self.app.library.liked_uris.remove(&track.uri);
            self.local_sc_likes.retain(|t| t.uri != track.uri);
            self.cloud_ym_likes.retain(|t| t.uri != track.uri);
        }

        self.rebuild_liked_tracks_list();

        if now_liked
            && self.wave.active
            && !self.wave.demo_mode
            && track.provider() == ProviderKind::Yandex
        {
            let batch_id = self
                .wave_track_batches
                .get(&track.uri)
                .cloned()
                .or_else(|| self.wave.current_batch_id.clone())
                .unwrap_or_default();
            self.dispatch_wave_feedback(WaveFeedbackKind::Like {
                track_id: track.native_id().to_owned(),
                batch_id,
            });
        }

        if track.provider() == ProviderKind::Yandex
            && self.app.auth.is_authenticated()
            && self.app.fault_simulation == FaultSimulation::None
            && let Some(lib) = self.providers.yandex_library.clone()
        {
            self.app.library.sync_pending_count =
                self.app.library.sync_pending_count.saturating_add(1);
            let uri = track.uri.clone();
            let native_id = track.native_id().to_owned();
            let tx = self.internal_tx.clone();
            tokio::spawn(async move {
                let result = lib.set_tracks_liked(&[native_id], now_liked).await;
                let _ = tx.send(InternalEvent::LikeSynced {
                    uri,
                    liked: now_liked,
                    result,
                });
            });
        }

        self.publish_app();
    }

    fn cmd_open_playlist(&mut self, playlist_id: String) {
        if let Some(hybrid) = self.hybrid_playlists.get(&playlist_id).cloned() {
            self.app.library.active_playlist = Some(ActivePlaylistState {
                playlist_id,
                status: LoadStatus::Ready,
                playlist: Some(hybrid),
            });
            self.publish_app();
            return;
        }

        if let Some(cached) = self.cloud_playlists_cache.get(&playlist_id).cloned() {
            self.app.library.active_playlist = Some(ActivePlaylistState {
                playlist_id: playlist_id.clone(),
                status: LoadStatus::Ready,
                playlist: Some(cached),
            });
            self.publish_app();
        } else {
            self.app.library.active_playlist = Some(ActivePlaylistState {
                playlist_id: playlist_id.clone(),
                status: LoadStatus::Loading,
                playlist: None,
            });
            self.publish_app();
        }

        let Some(kind) = playlist_id.strip_prefix("yandex:").map(str::to_owned) else {
            self.app.library.active_playlist = Some(ActivePlaylistState {
                playlist_id,
                status: LoadStatus::Error("Плейлист не найден".to_owned()),
                playlist: None,
            });
            self.publish_app();
            return;
        };

        if self.app.fault_simulation == FaultSimulation::Offline {
            self.app.library.active_playlist = Some(ActivePlaylistState {
                playlist_id,
                status: LoadStatus::Error("Нет подключения к сети".to_owned()),
                playlist: None,
            });
            self.publish_app();
            return;
        }

        let Some(lib) = self.providers.yandex_library.clone() else {
            return;
        };

        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let result = lib.fetch_playlist(&kind).await.map(|full| {
                let updated_at = full.summary.updated_at.unwrap_or_else(Utc::now);
                let items: Vec<PlaylistItem> = full
                    .tracks
                    .into_iter()
                    .enumerate()
                    .map(|(i, track)| PlaylistItem {
                        id: i64::try_from(i + 1).ok(),
                        track,
                        position_order: (i as f64 + 1.0) * 100.0,
                        added_at: updated_at,
                    })
                    .collect();
                Playlist {
                    summary: PlaylistSummary {
                        id: format!("yandex:{}", full.summary.playlist_kind),
                        origin: PlaylistOrigin::YandexCloud,
                        remote_kind: Some(full.summary.playlist_kind),
                        remote_revision: Some(full.summary.revision),
                        title: full.summary.title,
                        description: full.summary.description,
                        cover_url: full.summary.cover_url,
                        track_count: items.len(),
                        updated_at,
                    },
                    items,
                }
            });
            let _ = tx.send(InternalEvent::PlaylistLoaded {
                playlist_id,
                result,
            });
        });
    }

    fn cmd_create_hybrid_playlist(&mut self, title: String, description: Option<String>) {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return;
        }
        let id = format!("hybrid-{}", self.next_hybrid_seq);
        self.next_hybrid_seq = self.next_hybrid_seq.saturating_add(1);
        let now = Utc::now();
        let playlist = Playlist {
            summary: PlaylistSummary {
                id: id.clone(),
                origin: PlaylistOrigin::DoreHybrid,
                remote_kind: None,
                remote_revision: None,
                title: trimmed.to_owned(),
                description: description.filter(|d| !d.trim().is_empty()),
                cover_url: None,
                track_count: 0,
                updated_at: now,
            },
            items: Vec::new(),
        };
        self.hybrid_playlists.insert(id.clone(), playlist.clone());
        self.app.library.active_playlist = Some(ActivePlaylistState {
            playlist_id: id,
            status: LoadStatus::Ready,
            playlist: Some(playlist),
        });
        self.rebuild_library_views();
        self.push_toast(
            ToastKind::Success,
            format!("Создан гибридный плейлист «{trimmed}»"),
        );
        self.publish_app();
    }

    fn cmd_clone_cloud_to_hybrid(&mut self, playlist_id: &str) {
        let source = self
            .cloud_playlists_cache
            .get(playlist_id)
            .cloned()
            .or_else(|| {
                self.app
                    .library
                    .active_playlist
                    .as_ref()
                    .filter(|a| a.playlist_id == playlist_id)
                    .and_then(|a| a.playlist.clone())
            });

        let Some(src) = source else {
            self.push_toast(ToastKind::Error, "Сначала откройте облачный плейлист");
            self.publish_app();
            return;
        };

        let id = format!("hybrid-{}", self.next_hybrid_seq);
        self.next_hybrid_seq = self.next_hybrid_seq.saturating_add(1);
        let new_title = format!("{} (Гибрид)", src.summary.title);
        let cloned = Playlist {
            summary: PlaylistSummary {
                id: id.clone(),
                origin: PlaylistOrigin::DoreHybrid,
                remote_kind: None,
                remote_revision: None,
                title: new_title.clone(),
                description: src.summary.description,
                cover_url: src.summary.cover_url,
                track_count: src.items.len(),
                updated_at: Utc::now(),
            },
            items: src.items,
        };
        self.hybrid_playlists.insert(id.clone(), cloned.clone());
        self.app.library.active_playlist = Some(ActivePlaylistState {
            playlist_id: id,
            status: LoadStatus::Ready,
            playlist: Some(cloned),
        });
        self.rebuild_library_views();
        self.push_toast(
            ToastKind::Success,
            format!("Скопирован в гибридный плейлист «{new_title}»"),
        );
        self.publish_app();
    }

    fn cmd_delete_hybrid_playlist(&mut self, playlist_id: &str) {
        if let Some(removed) = self.hybrid_playlists.remove(playlist_id) {
            if self
                .app
                .library
                .active_playlist
                .as_ref()
                .is_some_and(|a| a.playlist_id == playlist_id)
            {
                self.app.library.active_playlist = None;
            }
            self.rebuild_library_views();
            self.push_toast(
                ToastKind::Info,
                format!("Плейлист «{}» удалён", removed.summary.title),
            );
            self.publish_app();
        }
    }

    fn cmd_add_track_to_playlist(&mut self, playlist_id: &str, track: UnifiedTrack) {
        if let Some(pl) = self.hybrid_playlists.get_mut(playlist_id) {
            let next_order = pl
                .items
                .last()
                .map_or(100.0, |item| item.position_order + 100.0);
            pl.items.push(PlaylistItem {
                id: i64::try_from(pl.items.len() + 1).ok(),
                track: track.clone(),
                position_order: next_order,
                added_at: Utc::now(),
            });
            pl.summary.track_count = pl.items.len();
            pl.summary.updated_at = Utc::now();
            if pl.summary.cover_url.is_none() {
                pl.summary.cover_url = track.artwork_url.clone();
            }
            let pl_title = pl.summary.title.clone();
            let updated_pl = pl.clone();
            if self
                .app
                .library
                .active_playlist
                .as_ref()
                .is_some_and(|a| a.playlist_id == playlist_id)
            {
                self.app.library.active_playlist = Some(ActivePlaylistState {
                    playlist_id: playlist_id.to_owned(),
                    status: LoadStatus::Ready,
                    playlist: Some(updated_pl),
                });
            }
            self.rebuild_library_views();
            self.push_toast(
                ToastKind::Success,
                format!("«{}» добавлен в «{pl_title}»", track.title),
            );
            self.publish_app();
            return;
        }

        // Cloud Yandex playlist mutation
        if let Some(pl) = self.cloud_playlists_cache.get_mut(playlist_id) {
            if track.provider() != ProviderKind::Yandex {
                self.push_toast(
                    ToastKind::Error,
                    "Треки SoundCloud можно добавлять только в гибридные плейлисты Dore",
                );
                self.publish_app();
                return;
            }
            let Some(kind) = pl.summary.remote_kind.clone() else {
                return;
            };
            let base_revision = pl.summary.remote_revision.unwrap_or(1);
            let insert_at = pl.items.len();
            pl.items.push(PlaylistItem {
                id: i64::try_from(insert_at + 1).ok(),
                track: track.clone(),
                position_order: (insert_at as f64 + 1.0) * 100.0,
                added_at: Utc::now(),
            });
            pl.summary.track_count = pl.items.len();
            let updated_pl = pl.clone();

            if self
                .app
                .library
                .active_playlist
                .as_ref()
                .is_some_and(|a| a.playlist_id == playlist_id)
            {
                self.app.library.active_playlist = Some(ActivePlaylistState {
                    playlist_id: playlist_id.to_owned(),
                    status: LoadStatus::Ready,
                    playlist: Some(updated_pl),
                });
            }

            if let Some(lib) = self.providers.yandex_library.clone() {
                let diff = PlaylistDiff::insert(
                    insert_at,
                    vec![PlaylistTrackRef {
                        native_id: track.native_id().to_owned(),
                        album_id: track.album.as_ref().and_then(|a| a.id.clone()),
                    }],
                );
                let pid = playlist_id.to_owned();
                let tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    let result = lib.change_playlist(&kind, base_revision, diff).await;
                    let _ = tx.send(InternalEvent::CloudPlaylistMutated {
                        playlist_id: pid,
                        result,
                    });
                });
            }
            self.rebuild_library_views();
            self.push_toast(ToastKind::Success, "Трек добавлен в облачный плейлист");
            self.publish_app();
        }
    }

    fn cmd_remove_track_from_playlist(&mut self, playlist_id: &str, index: usize) {
        if let Some(pl) = self.hybrid_playlists.get_mut(playlist_id)
            && index < pl.items.len()
        {
            pl.items.remove(index);
            pl.summary.track_count = pl.items.len();
            pl.summary.updated_at = Utc::now();
            let updated_pl = pl.clone();
            if self
                .app
                .library
                .active_playlist
                .as_ref()
                .is_some_and(|a| a.playlist_id == playlist_id)
            {
                self.app.library.active_playlist = Some(ActivePlaylistState {
                    playlist_id: playlist_id.to_owned(),
                    status: LoadStatus::Ready,
                    playlist: Some(updated_pl),
                });
            }
            self.rebuild_library_views();
            self.publish_app();
            return;
        }

        if let Some(pl) = self.cloud_playlists_cache.get_mut(playlist_id)
            && index < pl.items.len()
        {
            let removed = pl.items.remove(index);
            pl.summary.track_count = pl.items.len();
            let Some(kind) = pl.summary.remote_kind.clone() else {
                return;
            };
            let base_revision = pl.summary.remote_revision.unwrap_or(1);
            let updated_pl = pl.clone();
            if self
                .app
                .library
                .active_playlist
                .as_ref()
                .is_some_and(|a| a.playlist_id == playlist_id)
            {
                self.app.library.active_playlist = Some(ActivePlaylistState {
                    playlist_id: playlist_id.to_owned(),
                    status: LoadStatus::Ready,
                    playlist: Some(updated_pl),
                });
            }

            if let Some(lib) = self.providers.yandex_library.clone() {
                let diff = PlaylistDiff::delete(
                    index,
                    index + 1,
                    vec![PlaylistTrackRef {
                        native_id: removed.track.native_id().to_owned(),
                        album_id: removed.track.album.as_ref().and_then(|a| a.id.clone()),
                    }],
                );
                let pid = playlist_id.to_owned();
                let tx = self.internal_tx.clone();
                tokio::spawn(async move {
                    let result = lib.change_playlist(&kind, base_revision, diff).await;
                    let _ = tx.send(InternalEvent::CloudPlaylistMutated {
                        playlist_id: pid,
                        result,
                    });
                });
            }
            self.rebuild_library_views();
            self.publish_app();
        }
    }

    fn cmd_reorder_playlist_track(&mut self, playlist_id: &str, from: usize, to: usize) {
        if let Some(pl) = self.hybrid_playlists.get_mut(playlist_id) {
            let len = pl.items.len();
            if from < len && to < len && from != to {
                let item = pl.items.remove(from);
                pl.items.insert(to, item);
                for (i, entry) in pl.items.iter_mut().enumerate() {
                    entry.position_order = (i as f64 + 1.0) * 100.0;
                }
                pl.summary.updated_at = Utc::now();
                let updated_pl = pl.clone();
                if self
                    .app
                    .library
                    .active_playlist
                    .as_ref()
                    .is_some_and(|a| a.playlist_id == playlist_id)
                {
                    self.app.library.active_playlist = Some(ActivePlaylistState {
                        playlist_id: playlist_id.to_owned(),
                        status: LoadStatus::Ready,
                        playlist: Some(updated_pl),
                    });
                }
                self.publish_app();
            }
        }
    }

    fn cmd_generate_stress_playlist(&mut self, count: usize) {
        let clamped = count.clamp(100, 5_000);
        let id = "hybrid-stress-1200".to_owned();
        let now = Utc::now();
        let seed_tracks = build_seed_demo_tracks();
        let mut items = Vec::with_capacity(clamped);

        for i in 0..clamped {
            let base = seed_tracks
                .get(i % seed_tracks.len())
                .cloned()
                .unwrap_or_else(|| fallback_demo_track(i));
            let provider = if i % 2 == 0 {
                ProviderKind::Yandex
            } else {
                ProviderKind::SoundCloud
            };
            let uri = TrackUri::new(provider, format!("stress-{}", i + 1))
                .unwrap_or_else(|_| base.uri.clone());
            let track = UnifiedTrack {
                uri,
                title: format!("{} · #{}", base.title, i + 1),
                duration_ms: 150_000 + ((i as u64 * 7_919) % 180_000),
                ..base
            };
            items.push(PlaylistItem {
                id: i64::try_from(i + 1).ok(),
                track,
                position_order: (i as f64 + 1.0) * 100.0,
                added_at: now,
            });
        }

        let playlist = Playlist {
            summary: PlaylistSummary {
                id: id.clone(),
                origin: PlaylistOrigin::DoreHybrid,
                remote_kind: None,
                remote_revision: None,
                title: format!("Тест виртуализации ({clamped} треков)"),
                description: Some(
                    "Синтетический гибридный плейлист для проверки плавности прокрутки 1000+ строк"
                        .to_owned(),
                ),
                cover_url: None,
                track_count: items.len(),
                updated_at: now,
            },
            items,
        };

        self.hybrid_playlists.insert(id.clone(), playlist.clone());
        self.app.library.active_playlist = Some(ActivePlaylistState {
            playlist_id: id,
            status: LoadStatus::Ready,
            playlist: Some(playlist),
        });
        self.rebuild_library_views();
        self.push_toast(
            ToastKind::Success,
            format!("Создан плейлист на {clamped} треков для теста виртуализации"),
        );
        self.publish_app();
    }

    fn cmd_retry_provider(&mut self, kind: ProviderKind) {
        if self.app.fault_simulation != FaultSimulation::None {
            self.app.fault_simulation = FaultSimulation::None;
            self.recompute_health();
        }
        match kind {
            ProviderKind::Yandex => {
                if self.app.auth.is_authenticated() {
                    self.cmd_refresh_library();
                } else {
                    self.handle_validate_session();
                }
            }
            ProviderKind::SoundCloud => {
                self.health.soundcloud = ProviderHealth::Healthy;
                self.publish_health();
                if !self.app.search.query.trim().is_empty() {
                    let q = self.app.search.query.clone();
                    let s = self.app.search.scope;
                    self.cmd_search(q, s);
                }
            }
            ProviderKind::Local => {}
        }
        self.publish_app();
    }

    fn cmd_set_fault_simulation(&mut self, sim: FaultSimulation) {
        self.app.fault_simulation = sim;
        self.recompute_health();
        if sim == FaultSimulation::YandexAuthRequired {
            let previous = self.app.auth.account().cloned();
            self.app.auth = AuthStatus::Expired { previous };
        }
        self.push_toast(ToastKind::Info, format!("Режим имитации: {}", sim.label()));
        self.publish_app();
        self.publish_health();
    }

    fn recompute_health(&mut self) {
        let now = Some(Utc::now().timestamp());
        let ym_ok = ServerStatusSnapshot {
            status: ServerReachability::Online,
            latency_ms: Some(38),
            error: None,
            checked_at_secs: now,
        };
        let sc_ok = ServerStatusSnapshot {
            status: ServerReachability::Online,
            latency_ms: Some(94),
            error: None,
            checked_at_secs: now,
        };
        let offline_snap = ServerStatusSnapshot {
            status: ServerReachability::Unreachable,
            latency_ms: None,
            error: Some("нет подключения к сети".to_owned()),
            checked_at_secs: now,
        };

        match self.app.fault_simulation {
            FaultSimulation::None => {
                self.health.offline = false;
                self.health.yandex = if self.app.auth.is_authenticated() {
                    ProviderHealth::Healthy
                } else {
                    ProviderHealth::AuthRequired
                };
                self.health.soundcloud = ProviderHealth::Healthy;
                self.health.yandex_server = ym_ok;
                self.health.soundcloud_server = sc_ok;
            }
            FaultSimulation::Offline => {
                self.health.offline = true;
                self.health.yandex = ProviderHealth::Offline;
                self.health.soundcloud = ProviderHealth::Offline;
                self.health.yandex_server = offline_snap.clone();
                self.health.soundcloud_server = offline_snap;
            }
            FaultSimulation::YandexAuthRequired => {
                self.health.offline = false;
                self.health.yandex = ProviderHealth::AuthRequired;
                self.health.soundcloud = ProviderHealth::Healthy;
                self.health.yandex_server = ym_ok;
                self.health.soundcloud_server = sc_ok;
            }
            FaultSimulation::SoundCloudDegraded => {
                self.health.offline = false;
                self.health.yandex = if self.app.auth.is_authenticated() {
                    ProviderHealth::Healthy
                } else {
                    ProviderHealth::AuthRequired
                };
                self.health.soundcloud = ProviderHealth::Degraded(
                    "SoundCloud временно недоступен (circuit open)".to_owned(),
                );
                self.health.yandex_server = ym_ok;
                self.health.soundcloud_server = ServerStatusSnapshot {
                    status: ServerReachability::Unreachable,
                    latency_ms: None,
                    error: Some("таймаут / circuit open".to_owned()),
                    checked_at_secs: now,
                };
            }
            FaultSimulation::YandexDegraded => {
                self.health.offline = false;
                self.health.yandex =
                    ProviderHealth::Degraded("Яндекс Музыка временно не отвечает (503)".to_owned());
                self.health.soundcloud = ProviderHealth::Healthy;
                self.health.yandex_server = ServerStatusSnapshot {
                    status: ServerReachability::Unreachable,
                    latency_ms: None,
                    error: Some("HTTP 503".to_owned()),
                    checked_at_secs: now,
                };
                self.health.soundcloud_server = sc_ok;
            }
        }
    }

    fn handle_internal_event(&mut self, ev: InternalEvent) {
        match ev {
            InternalEvent::SearchFinished { generation, result } => {
                if generation != self.search_generation {
                    return;
                }
                match result {
                    Ok(resp) => {
                        for rep in &resp.providers {
                            match (&rep.provider, &rep.status) {
                                (
                                    ProviderKind::Yandex,
                                    ProviderSearchStatus::Degraded(ProviderError::Unauthorized),
                                ) => {
                                    self.health.yandex = ProviderHealth::AuthRequired;
                                }
                                (ProviderKind::Yandex, ProviderSearchStatus::Degraded(err)) => {
                                    self.health.yandex = ProviderHealth::Degraded(err.to_string());
                                }
                                (ProviderKind::Yandex, ProviderSearchStatus::Ok { .. })
                                    if self.app.fault_simulation == FaultSimulation::None =>
                                {
                                    self.health.yandex = ProviderHealth::Healthy;
                                }
                                (ProviderKind::SoundCloud, ProviderSearchStatus::Degraded(err)) => {
                                    self.health.soundcloud =
                                        ProviderHealth::Degraded(err.to_string());
                                }
                                (ProviderKind::SoundCloud, ProviderSearchStatus::TimedOut) => {
                                    self.health.soundcloud =
                                        ProviderHealth::Degraded("таймаут поиска".to_owned());
                                }
                                (ProviderKind::SoundCloud, ProviderSearchStatus::Ok { .. })
                                    if self.app.fault_simulation == FaultSimulation::None =>
                                {
                                    self.health.soundcloud = ProviderHealth::Healthy;
                                }
                                _ => {}
                            }
                        }
                        self.app.search.hits = resp.hits;
                        self.app.search.providers = resp.providers;
                        self.app.search.status = LoadStatus::Ready;
                        self.publish_health();
                        self.publish_app();
                    }
                    Err(SearchError::Cancelled) => {}
                }
            }
            InternalEvent::AuthFinished {
                token_to_save,
                result,
            } => match result {
                Ok(account) => {
                    if let (Some(tok), Some(persistence)) =
                        (&token_to_save, &self.providers.token_persistence)
                        && let Err(err) = (persistence.save)(tok)
                    {
                        self.push_toast(
                            ToastKind::Info,
                            format!("Вход выполнен, но keyring недоступен ({err})"),
                        );
                    }
                    let login_label = account
                        .display_name
                        .clone()
                        .unwrap_or_else(|| account.login.clone());
                    self.app.auth = AuthStatus::Authenticated(account);
                    if self.app.fault_simulation == FaultSimulation::YandexAuthRequired {
                        self.app.fault_simulation = FaultSimulation::None;
                    }
                    self.recompute_health();
                    if token_to_save.is_some() {
                        self.push_toast(ToastKind::Success, format!("Вы вошли как {login_label}"));
                    }
                    self.publish_health();
                    self.publish_app();
                    let _ = self.self_cmd_tx.try_send(UiCommand::RefreshLibrary);
                }
                Err(ProviderError::Unauthorized) => {
                    let prev = self.app.auth.account().cloned();
                    self.app.auth = if token_to_save.is_some() {
                        self.push_toast(ToastKind::Error, "Недействительный токен Яндекс Музыки");
                        AuthStatus::SignedOut
                    } else if prev.is_some() {
                        AuthStatus::Expired { previous: prev }
                    } else {
                        AuthStatus::SignedOut
                    };
                    self.recompute_health();
                    self.publish_health();
                    self.publish_app();
                }
                Err(err) => {
                    self.app.auth = AuthStatus::SignedOut;
                    self.health.yandex = ProviderHealth::Degraded(err.to_string());
                    self.push_toast(ToastKind::Error, format!("Ошибка входа: {err}"));
                    self.publish_health();
                    self.publish_app();
                }
            },
            InternalEvent::LibraryFinished { likes, playlists } => {
                match likes {
                    Ok(tracks) => {
                        self.cloud_ym_likes = tracks;
                        self.app.library.likes_status = LoadStatus::Ready;
                        self.rebuild_liked_tracks_list();
                    }
                    Err(ProviderError::Unauthorized) => {
                        let prev = self.app.auth.account().cloned();
                        self.app.auth = AuthStatus::Expired { previous: prev };
                        self.app.library.likes_status = LoadStatus::AuthRequired;
                        self.health.yandex = ProviderHealth::AuthRequired;
                        self.publish_health();
                    }
                    Err(err) => {
                        self.app.library.likes_status = LoadStatus::Error(err.to_string());
                    }
                }

                match playlists {
                    Ok(remote_summaries) => {
                        self.app.library.playlists =
                            collect_playlist_summaries(&self.hybrid_playlists, &remote_summaries);
                        self.app.library.playlists_status = LoadStatus::Ready;
                    }
                    Err(ProviderError::Unauthorized) => {
                        self.app.library.playlists_status = LoadStatus::AuthRequired;
                    }
                    Err(err) => {
                        self.app.library.playlists_status = LoadStatus::Error(err.to_string());
                    }
                }

                self.publish_app();
            }
            InternalEvent::PlaylistLoaded {
                playlist_id,
                result,
            } => {
                match result {
                    Ok(playlist) => {
                        self.cloud_playlists_cache
                            .insert(playlist_id.clone(), playlist.clone());
                        if self
                            .app
                            .library
                            .active_playlist
                            .as_ref()
                            .is_some_and(|a| a.playlist_id == playlist_id)
                        {
                            self.app.library.active_playlist = Some(ActivePlaylistState {
                                playlist_id,
                                status: LoadStatus::Ready,
                                playlist: Some(playlist),
                            });
                        }
                    }
                    Err(err) => {
                        if self
                            .app
                            .library
                            .active_playlist
                            .as_ref()
                            .is_some_and(|a| a.playlist_id == playlist_id)
                        {
                            self.app.library.active_playlist = Some(ActivePlaylistState {
                                playlist_id,
                                status: LoadStatus::Error(err.to_string()),
                                playlist: None,
                            });
                        }
                    }
                }
                self.publish_app();
            }
            InternalEvent::WaveStarted {
                seeds,
                settings,
                result,
            } => match result {
                Ok(session) => {
                    let batch_id = session.initial_batch.batch_id.clone();
                    let tracks: Vec<UnifiedTrack> = session
                        .initial_batch
                        .tracks
                        .iter()
                        .map(|item| item.track.clone())
                        .collect();

                    self.wave_track_batches.clear();
                    for t in &tracks {
                        self.wave_track_batches
                            .insert(t.uri.clone(), batch_id.clone());
                    }

                    self.wave.active = true;
                    self.wave.demo_mode = false;
                    self.wave.status = LoadStatus::Ready;
                    self.wave.seeds = seeds;
                    self.wave.settings = settings.clone();
                    self.wave.session_id = Some(session.session_id.clone());
                    self.wave.current_batch_id = Some(batch_id);
                    self.wave.vibe_summary = Some(describe_wave_settings(&settings));
                    self.active_wave_session = Some(session);

                    self.dispatch_wave_feedback(WaveFeedbackKind::RadioStarted);

                    self.app.queue.mode = QueueMode::MyWave;
                    self.app.queue.items = tracks;
                    self.app.queue.current_index = if self.app.queue.items.is_empty() {
                        None
                    } else {
                        Some(0)
                    };

                    if let Some(first) = self.app.queue.items.first().cloned() {
                        self.start_playing_track(first);
                    }
                    self.update_wave_upcoming_count();
                    self.publish_wave();
                    self.publish_app();
                }
                Err(ProviderError::Unauthorized) => {
                    self.wave.active = false;
                    self.wave.status = LoadStatus::AuthRequired;
                    self.health.yandex = ProviderHealth::AuthRequired;
                    self.publish_wave();
                    self.publish_health();
                }
                Err(err) => {
                    self.wave.active = false;
                    self.wave.status = LoadStatus::Error(err.to_string());
                    self.push_toast(
                        ToastKind::Error,
                        format!("Не удалось запустить «Мою волну»: {err}"),
                    );
                    self.publish_wave();
                    self.publish_app();
                }
            },
            InternalEvent::WaveBatchLoaded { result } => {
                self.wave_batch_in_flight = false;
                match result {
                    Ok(batch) => {
                        self.wave.current_batch_id = Some(batch.batch_id.clone());
                        for item in batch.tracks {
                            self.wave_track_batches
                                .insert(item.track.uri.clone(), batch.batch_id.clone());
                            self.app.queue.items.push(item.track);
                        }
                        self.update_wave_upcoming_count();
                        self.publish_app();
                    }
                    Err(err) => {
                        self.push_toast(
                            ToastKind::Error,
                            format!("Не удалось загрузить продолжение волны: {err}"),
                        );
                        self.publish_app();
                    }
                }
            }
            InternalEvent::LikeSynced { uri, liked, result } => {
                self.app.library.sync_pending_count =
                    self.app.library.sync_pending_count.saturating_sub(1);
                if let Err(err) = result {
                    self.push_toast(
                        ToastKind::Error,
                        format!(
                            "Не удалось синхронизировать {} ({uri}): {err}",
                            if liked {
                                "лайк"
                            } else {
                                "снятие лайка"
                            }
                        ),
                    );
                }
                self.publish_app();
            }
            InternalEvent::CloudPlaylistMutated {
                playlist_id,
                result,
            } => match result {
                Ok(new_revision) => {
                    if let Some(pl) = self.cloud_playlists_cache.get_mut(&playlist_id) {
                        pl.summary.remote_revision = Some(new_revision);
                    }
                    for summary in &mut self.app.library.playlists {
                        if summary.id == playlist_id {
                            summary.remote_revision = Some(new_revision);
                        }
                    }
                    self.publish_app();
                }
                Err(err) => {
                    self.push_toast(
                        ToastKind::Error,
                        format!("Не удалось синхронизировать плейлист: {err}"),
                    );
                    self.publish_app();
                }
            },
        }
    }

    fn rebuild_liked_tracks_list(&mut self) {
        let mut combined =
            Vec::with_capacity(self.local_sc_likes.len() + self.cloud_ym_likes.len());
        let mut seen = HashSet::new();
        for t in self.cloud_ym_likes.iter().chain(self.local_sc_likes.iter()) {
            if seen.insert(t.uri.clone()) {
                combined.push(t.clone());
            }
        }
        self.app.library.liked_uris = seen;
        self.app.library.liked_tracks = combined;
    }

    fn rebuild_library_views(&mut self) {
        self.rebuild_liked_tracks_list();
        let existing_cloud: Vec<PlaylistSummary> = self
            .app
            .library
            .playlists
            .iter()
            .filter(|p| p.origin == PlaylistOrigin::YandexCloud)
            .cloned()
            .collect();
        self.app.library.playlists =
            collect_playlist_summaries(&self.hybrid_playlists, &existing_cloud);
    }

    fn tick_progress(&mut self) {
        if self.app.playback != PlaybackStatus::Playing || self.app.current_track.is_none() {
            return;
        }

        self.progress.position_ms = self.progress.position_ms.saturating_add(PROGRESS_TICK_MS);
        self.progress.buffered_ratio = (self.progress.buffered_ratio + 0.015).min(1.0);
        self.progress.is_playing = true;

        if self.progress.position_ms >= self.progress.duration_ms && self.progress.duration_ms > 0 {
            self.cmd_next_track(false);
        } else {
            self.publish_progress();
        }
    }

    fn tick_spectrum(&mut self) {
        if !self.window_visible {
            return;
        }

        let is_playing = self.app.playback == PlaybackStatus::Playing
            && self.app.current_track.is_some()
            && !self.app.muted;

        if is_playing {
            self.synth_phase += 0.095;
            let vol = self.app.volume.max(0.25);
            let beat = ((self.synth_phase * 2.15).sin() * 0.5 + 0.5).powf(2.4);
            let swell = (self.synth_phase * 0.55).sin() * 0.5 + 0.5;

            let mut bass_sum = 0.0_f32;
            for (idx, bin) in self.spectrum.bins.iter_mut().enumerate() {
                let norm = idx as f32 / (SPECTRUM_BAND_COUNT as f32 - 1.0);
                let bass_weight = (1.0 - norm * 2.2).clamp(0.0, 1.0);
                let mid_weight = (1.0 - ((norm - 0.42) * 3.0).abs()).clamp(0.0, 1.0);
                let high_weight = ((norm - 0.55) * 2.2).clamp(0.0, 1.0);

                let harmonic =
                    ((self.synth_phase * (1.7 + norm * 5.2) + idx as f32 * 0.63).sin() * 0.5 + 0.5)
                        * 0.55
                        + ((self.synth_phase * (3.1 + norm * 2.4) + idx as f32 * 1.1).cos() * 0.5
                            + 0.5)
                            * 0.45;

                let target = (bass_weight * (0.28 + 0.72 * beat)
                    + mid_weight * (0.18 + 0.58 * harmonic * (0.5 + 0.5 * swell))
                    + high_weight * (0.10 + 0.45 * harmonic))
                    * vol;

                let clamped = target.clamp(0.04, 1.0);
                *bin = *bin * 0.48 + clamped * 0.52;
                if idx < 5 {
                    bass_sum += *bin;
                }
            }
            self.spectrum.bass_energy = (bass_sum / 5.0).clamp(0.0, 1.0);
            self.spectrum.is_active = true;
            self.publish_spectrum();
        } else if self.spectrum.is_active {
            let mut max_val = 0.0_f32;
            for bin in &mut self.spectrum.bins {
                *bin *= 0.82;
                if *bin > max_val {
                    max_val = *bin;
                }
            }
            self.spectrum.bass_energy *= 0.80;
            if max_val < 0.01 {
                self.spectrum = SpectrumBins::default();
            }
            self.publish_spectrum();
        }
    }
}

fn build_initial_app_state(has_initial_token: bool) -> AppState {
    AppState {
        auth: if has_initial_token {
            AuthStatus::Checking
        } else {
            AuthStatus::SignedOut
        },
        library: LibraryState::default(),
        is_mock_audio: true,
        ..AppState::default()
    }
}

fn adjust_index_after_move(cur: usize, from: usize, to: usize) -> usize {
    if cur == from {
        to
    } else if from < cur && cur <= to {
        cur - 1
    } else if to <= cur && cur < from {
        cur + 1
    } else {
        cur
    }
}

fn collect_playlist_summaries(
    hybrids: &HashMap<String, Playlist>,
    cloud: &[PlaylistSummary],
) -> Vec<PlaylistSummary> {
    let mut list: Vec<PlaylistSummary> = hybrids.values().map(|p| p.summary.clone()).collect();
    list.sort_by(|a, b| a.id.cmp(&b.id));
    list.extend(cloud.iter().cloned());
    list
}

fn apply_search_fault_overlay(
    resp: &mut dore_search::SearchResponse,
    sim: FaultSimulation,
    requested_scope: SearchScope,
) {
    match sim {
        FaultSimulation::SoundCloudDegraded
            if requested_scope.includes(ProviderKind::SoundCloud) =>
        {
            resp.hits
                .retain(|h| h.track.provider() != ProviderKind::SoundCloud);
            upsert_provider_report(
                &mut resp.providers,
                ProviderKind::SoundCloud,
                ProviderSearchStatus::Degraded(ProviderError::CircuitOpen),
            );
        }
        FaultSimulation::YandexAuthRequired if requested_scope.includes(ProviderKind::Yandex) => {
            resp.hits
                .retain(|h| h.track.provider() != ProviderKind::Yandex);
            upsert_provider_report(
                &mut resp.providers,
                ProviderKind::Yandex,
                ProviderSearchStatus::Degraded(ProviderError::Unauthorized),
            );
        }
        FaultSimulation::YandexDegraded if requested_scope.includes(ProviderKind::Yandex) => {
            resp.hits
                .retain(|h| h.track.provider() != ProviderKind::Yandex);
            upsert_provider_report(
                &mut resp.providers,
                ProviderKind::Yandex,
                ProviderSearchStatus::TimedOut,
            );
        }
        _ => {}
    }
}

fn upsert_provider_report(
    reports: &mut Vec<ProviderSearchReport>,
    provider: ProviderKind,
    status: ProviderSearchStatus,
) {
    if let Some(existing) = reports.iter_mut().find(|r| r.provider == provider) {
        existing.status = status;
    } else {
        reports.push(ProviderSearchReport {
            provider,
            status,
            elapsed: Duration::from_millis(12),
        });
    }
}

fn codec_label_for_track(
    track: &UnifiedTrack,
    settings: &AppSettings,
    auth: &AuthStatus,
) -> String {
    match track.provider() {
        ProviderKind::Yandex => {
            let has_plus = auth.account().is_none_or(|a| a.has_plus);
            match (settings.quality, has_plus) {
                (QualityPreference::Lossless, true) => "FLAC · Lossless".to_owned(),
                (QualityPreference::Economy, _) => "MP3 · 192 kbps".to_owned(),
                _ => "AAC · 320 kbps".to_owned(),
            }
        }
        ProviderKind::SoundCloud => "HLS AAC · 256 kbps".to_owned(),
        ProviderKind::Local => "ЛОК · FLAC".to_owned(),
    }
}

fn describe_wave_settings(settings: &WaveSettings) -> String {
    let mut parts = Vec::new();
    if let Some(div) = settings.diversity.as_deref() {
        let label = match div {
            "favorite" => "Любимое",
            "discover" => "Незнакомое",
            "popular" => "Популярное",
            _ => "Обычный баланс",
        };
        parts.push(label);
    }
    if let Some(mood) = settings.mood_energy.as_deref() {
        let label = match mood {
            "active" => "Бодрое",
            "calm" => "Спокойное",
            "happy" => "Весёлое",
            "sad" => "Грустное",
            _ => "Любое настроение",
        };
        parts.push(label);
    }
    if let Some(lang) = settings.language.as_deref() {
        let label = match lang {
            "russian" => "На русском",
            "not-russian" => "Иностранное",
            "without-words" => "Без слов",
            _ => "Любой язык",
        };
        parts.push(label);
    }
    if parts.is_empty() {
        "Персональный поток под ваш вкус".to_owned()
    } else {
        parts.join(" · ")
    }
}

fn fallback_demo_track(idx: usize) -> UnifiedTrack {
    let uri = TrackUri::soundcloud(format!("demo-fallback-{idx}"))
        .unwrap_or_else(|_| TrackUri::soundcloud("1").unwrap_or_else(|_| unreachable_uri()));
    UnifiedTrack {
        uri,
        title: format!("Ambient Study #{idx}"),
        artists: vec![Artist::named("Dore Collective")],
        album: None,
        duration_ms: 214_000,
        artwork_url: None,
        isrc: None,
        explicit: false,
        popularity: Some(120_000),
        availability: TrackAvailability::Available,
        loudness: None,
    }
}

fn unreachable_uri() -> TrackUri {
    match "dore://soundcloud/0".parse::<TrackUri>() {
        Ok(u) => u,
        Err(_) => unreachable_uri(),
    }
}

fn build_seed_demo_tracks() -> Vec<UnifiedTrack> {
    let specs: &[(&str, &str, &str, &str, u64, bool)] = &[
        (
            "dore://yandex/900101",
            "Midnight Telemetry",
            "Lorn & Kiasmos",
            "Nocturnal Signals",
            228_000,
            false,
        ),
        (
            "dore://soundcloud/800202",
            "Velvet Rain (Night Drive Edit)",
            "Bicep",
            "SoundCloud Exclusive",
            254_000,
            false,
        ),
        (
            "dore://yandex/900303",
            "Огни Ночного Проспекта",
            "СБПЧ",
            "Тёплый Свет",
            201_000,
            false,
        ),
        (
            "dore://soundcloud/800404",
            "Glass Horizon (Live Tape)",
            "Floating Points",
            "Late Session",
            296_000,
            false,
        ),
        (
            "dore://yandex/900505",
            "Pulse of Glass",
            "Moderat",
            "MORE D4TA",
            242_000,
            true,
        ),
        (
            "dore://soundcloud/800606",
            "Neon Drift (Slowed + Reverb)",
            "Kavinsky",
            "OutRun Bootlegs",
            268_000,
            false,
        ),
    ];

    specs
        .iter()
        .filter_map(|&(raw_uri, title, artist, album, duration_ms, explicit)| {
            let uri = raw_uri.parse::<TrackUri>().ok()?;
            Some(UnifiedTrack {
                uri,
                title: title.to_owned(),
                artists: vec![Artist::named(artist)],
                album: Some(Album {
                    id: None,
                    title: album.to_owned(),
                    year: Some(2025),
                    artwork_url: None,
                }),
                duration_ms,
                artwork_url: None,
                isrc: None,
                explicit,
                popularity: Some(450_000),
                availability: TrackAvailability::Available,
                loudness: None,
            })
        })
        .collect()
}

fn build_seed_sc_likes() -> Vec<UnifiedTrack> {
    build_seed_demo_tracks()
        .into_iter()
        .filter(|t| t.provider() == ProviderKind::SoundCloud)
        .collect()
}

fn build_seed_hybrid_playlists() -> Vec<Playlist> {
    let now = Utc::now();
    let tracks = build_seed_demo_tracks();

    let items_drive: Vec<PlaylistItem> = tracks
        .iter()
        .take(4)
        .enumerate()
        .map(|(i, t)| PlaylistItem {
            id: i64::try_from(i + 1).ok(),
            track: t.clone(),
            position_order: (i as f64 + 1.0) * 100.0,
            added_at: now,
        })
        .collect();

    let items_focus: Vec<PlaylistItem> = tracks
        .iter()
        .skip(2)
        .enumerate()
        .map(|(i, t)| PlaylistItem {
            id: i64::try_from(i + 1).ok(),
            track: t.clone(),
            position_order: (i as f64 + 1.0) * 100.0,
            added_at: now,
        })
        .collect();

    vec![
        Playlist {
            summary: PlaylistSummary {
                id: "hybrid-1".to_owned(),
                origin: PlaylistOrigin::DoreHybrid,
                remote_kind: None,
                remote_revision: None,
                title: "Ночной Драйв · Hybrid".to_owned(),
                description: Some(
                    "Смешанный плейлист Dore: треки из Яндекс Музыки и SoundCloud вместе"
                        .to_owned(),
                ),
                cover_url: None,
                track_count: items_drive.len(),
                updated_at: now,
            },
            items: items_drive,
        },
        Playlist {
            summary: PlaylistSummary {
                id: "hybrid-2".to_owned(),
                origin: PlaylistOrigin::DoreHybrid,
                remote_kind: None,
                remote_revision: None,
                title: "Фокус и Код".to_owned(),
                description: Some(
                    "Электроника, эмбиент и лайв-сеты для глубокой работы".to_owned(),
                ),
                cover_url: None,
                track_count: items_focus.len(),
                updated_at: now,
            },
            items: items_focus,
        },
    ]
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mock_core_plays_seeks_toggles_likes_and_manages_hybrid_playlists() {
        let core = MockCore::spawn(MockCoreProviders::standalone());
        let mut app_rx = core.subscribe_app_state();
        let mut progress_rx = core.subscribe_progress();

        // Start demo wave
        core.send(UiCommand::StartDemoWave {
            settings: WaveSettings::default(),
        })
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if app_rx.borrow().playback == PlaybackStatus::Playing {
                    break;
                }
                app_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("demo wave should begin playing");

        assert!(app_rx.borrow().current_track.is_some());

        // Seek forward
        core.send(UiCommand::Seek(Duration::from_secs(42))).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if progress_rx.borrow().position_ms >= 42_000 {
                    break;
                }
                progress_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("seek should update isolated PlaybackProgress signal");

        // Create hybrid playlist & add track
        core.send(UiCommand::CreateHybridPlaylist {
            title: "My Mix".to_owned(),
            description: Some("YM + SC".to_owned()),
        })
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if app_rx
                    .borrow()
                    .library
                    .playlists
                    .iter()
                    .any(|p| p.title == "My Mix")
                {
                    break;
                }
                app_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("hybrid playlist should be created");

        // Verify stress playlist generator produces 1200 tracks
        core.send(UiCommand::GenerateStressPlaylist { count: 1_200 })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if app_rx
                    .borrow()
                    .library
                    .active_playlist
                    .as_ref()
                    .and_then(|a| a.playlist.as_ref())
                    .is_some_and(|p| p.items.len() == 1_200)
                {
                    break;
                }
                app_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("stress playlist should contain 1200 items");
    }

    #[tokio::test]
    async fn fault_simulation_updates_health_and_offline_search() {
        let core = MockCore::spawn(MockCoreProviders::standalone());
        let mut health_rx = core.subscribe_health();
        let mut app_rx = core.subscribe_app_state();

        core.send(UiCommand::SetFaultSimulation(FaultSimulation::Offline))
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if health_rx.borrow().offline {
                    break;
                }
                health_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("offline simulation should mark health offline");

        core.send(UiCommand::Search {
            query: "daft punk".to_owned(),
            scope: SearchScope::All,
        })
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(app_rx.borrow().search.status, LoadStatus::Error(_)) {
                    break;
                }
                app_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("offline search should produce error state");
    }

    #[tokio::test]
    async fn spectrum_ticks_while_visible_and_pauses_when_window_hidden() {
        let core = MockCore::spawn(MockCoreProviders::standalone());
        let mut spectrum_rx = core.subscribe_spectrum();

        core.send(UiCommand::StartDemoWave {
            settings: WaveSettings::default(),
        })
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let s = *spectrum_rx.borrow();
                if s.is_active && s.bass_energy > 0.01 {
                    break;
                }
                spectrum_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("spectrum should emit active bass energy while playing");

        core.send(UiCommand::SetWindowVisible(false)).unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let s = *spectrum_rx.borrow();
                if !s.is_active && s.bass_energy == 0.0 {
                    break;
                }
                spectrum_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("spectrum should reset to zero when window is hidden");
    }

    #[tokio::test]
    async fn hybrid_playlist_reorder_and_remove_update_items() {
        let core = MockCore::spawn(MockCoreProviders::standalone());
        let mut app_rx = core.subscribe_app_state();

        core.send(UiCommand::OpenPlaylist("hybrid-1".to_owned()))
            .unwrap();

        let initial_uris: Vec<TrackUri> = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(pl) = app_rx
                    .borrow()
                    .library
                    .active_playlist
                    .as_ref()
                    .and_then(|a| a.playlist.as_ref())
                    && pl.summary.id == "hybrid-1"
                {
                    break pl.items.iter().map(|i| i.track.uri.clone()).collect();
                }
                app_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("hybrid-1 should open");
        assert!(initial_uris.len() >= 2);

        core.send(UiCommand::ReorderPlaylistTrack {
            playlist_id: "hybrid-1".to_owned(),
            from: 0,
            to: 1,
        })
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(pl) = app_rx
                    .borrow()
                    .library
                    .active_playlist
                    .as_ref()
                    .and_then(|a| a.playlist.as_ref())
                    && pl.items[0].track.uri == initial_uris[1]
                    && pl.items[1].track.uri == initial_uris[0]
                {
                    break;
                }
                app_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("reordering should swap track positions");

        let expected_len = initial_uris.len() - 1;
        core.send(UiCommand::RemoveTrackFromPlaylist {
            playlist_id: "hybrid-1".to_owned(),
            index: 0,
        })
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(pl) = app_rx
                    .borrow()
                    .library
                    .active_playlist
                    .as_ref()
                    .and_then(|a| a.playlist.as_ref())
                    && pl.items.len() == expected_len
                {
                    break;
                }
                app_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("removing should decrement track count");
    }
}
