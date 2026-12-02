//! Live production core runtime (`DoreCore`) implementing [`CoreHandle`] (Block C4 + C5).
//!
//! Replaces [`crate::MockCore`] behind the exact same [`CoreHandle`] contract without modifying
//! any Dioxus UI views: wires real `dore-audio`, `dore-storage`, `dore-platform`, `Supervisor`,
//! `StreamResolver`, `QueueManager`, `RotorWaveController` + `FeedbackSender`, `LibrarySyncEngine`,
//! and `SearchAggregator`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dore_audio::{
    AudioEngineConfig, AudioEngineHandle, AudioEvent, AudioInputSource, PlaybackTelemetry,
    SpectrumSnapshot, StreamReResolver, TrackLoadRequest,
};
use dore_domain::{
    AccountInfo, Artist, AuthProvider, Loudness, MusicProvider, ProviderError, ProviderKind,
    RadioWaveProvider, ResolvedStream, SecretToken, TrackAvailability, TrackUri, UnifiedTrack,
    UserLibraryProvider, WaveSeed, WaveSettings,
};
use dore_net::{CircuitStateSnapshot, NetClient};
use dore_platform::{
    CredentialStore, DiscordActivity, DiscordRpcHandle, MediaControlCommand, MediaPlaybackState,
    MediaTrackMetadata, PlatformMediaControls, save_json_atomic,
};
use dore_search::{SearchAggregator, SearchError, SearchResponse, SearchScope};
use dore_storage::Storage;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::contract::{
    ActivePlaylistState, AppSettings, AppState, AuthStatus, CoreCommandError, CoreHandle,
    LibraryState, LoadStatus, PlaybackProgress, PlaybackStatus, ProviderHealth,
    SPECTRUM_BAND_COUNT, ServerReachability, ServerStatusSnapshot, ServiceHealth, SpectrumBins,
    SubsystemHealth, ToastKind, ToastMessage, UiCommand, WaveState,
};
use crate::queue::{
    FailureDecision, PersistedPlaybackSession, QueueManager, SAVED_SESSION_STATE_KEY,
};
use crate::resolver::{StreamResolver, format_codec_label};
use crate::supervisor::{ServiceStatusEvent, Supervisor};
use crate::sync::{CLOUD_SYNC_INTERVAL, LibrarySyncEngine, SyncEvent};
use crate::wave::{
    FeedbackSender, QueuedFeedback, RotorWaveController, WAVE_CLIENT_FROM_KEY,
    format_wave_vibe_summary, run_feedback_worker,
};

const COMMAND_CHANNEL_CAPACITY: usize = 256;
const SERVER_PROBE_INTERVAL: Duration = Duration::from_secs(60);
const SERVER_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const HIGH_LATENCY_THRESHOLD_MS: u64 = 500;
const YANDEX_PROBE_URL: &str = "https://api.music.yandex.net/account/status";
const SOUNDCLOUD_PROBE_URL: &str = "https://api-v2.soundcloud.com/";

/// Bundle of provider trait objects rebuilt when network settings (e.g. proxy URL) change.
pub struct ProviderBundle {
    /// Shared HTTP client with per-provider circuit breakers and rate limits.
    pub net: NetClient,
    /// Yandex Music catalog & stream provider.
    pub yandex_music: Option<Arc<dyn MusicProvider>>,
    /// Yandex authentication provider.
    pub yandex_auth: Option<Arc<dyn AuthProvider>>,
    /// Yandex cloud library provider.
    pub yandex_library: Option<Arc<dyn UserLibraryProvider>>,
    /// Yandex Rotor "Моя волна" provider.
    pub yandex_wave: Option<Arc<dyn RadioWaveProvider>>,
    /// SoundCloud catalog & stream provider.
    pub soundcloud: Option<Arc<dyn MusicProvider>>,
    /// Yandex Music URL playlist importer.
    pub yandex_playlist_import: Option<Arc<dyn dore_domain::PlaylistImportProvider>>,
    /// SoundCloud URL playlist importer.
    pub sc_playlist_import: Option<Arc<dyn dore_domain::PlaylistImportProvider>>,
    /// Parallel unified search aggregator.
    pub search: Arc<SearchAggregator>,
}

/// Optional callback supplied by `apps/dore-desktop` to rebuild [`ProviderBundle`] when `proxy_url` changes.
pub type ProxyRebuildFn = Arc<
    dyn Fn(Option<String>, Option<SecretToken>) -> Result<ProviderBundle, String> + Send + Sync,
>;

/// Optional callback returning the currently cached SoundCloud `client_id` so `dore-core` persists it in SQLite.
pub type SoundCloudClientIdGetter = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>
        + Send
        + Sync,
>;

/// Optional callback invalidating the cached SoundCloud `client_id` & cooldown on manual Retry.
pub type SoundCloudClientIdInvalidator =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

/// Optional callback invoked when the user acknowledges/dismisses a previous-run crash report.
pub type CrashAckFn = Arc<dyn Fn(Option<PathBuf>) + Send + Sync>;

/// Dependencies injected into [`DoreCore::spawn`].
pub struct DoreCoreDependencies {
    /// Active provider trait objects and `NetClient`.
    pub providers: ProviderBundle,
    /// Local SQLite storage engine.
    pub storage: Storage,
    /// OS keyring credential store with memory fallback.
    pub credentials: CredentialStore,
    /// Optional OS media controls handle (can also be attached later once window HWND exists).
    pub media_controls: PlatformMediaControls,
    /// Optional live proxy reconfiguration factory.
    pub proxy_rebuild: Option<ProxyRebuildFn>,
    /// Optional SoundCloud `client_id` getter for persisting refreshed IDs into `PROVIDER_STATE`.
    pub sc_client_id_getter: Option<SoundCloudClientIdGetter>,
    /// Optional SoundCloud `client_id` invalidator for manual Retry recovery.
    pub sc_client_id_invalidator: Option<SoundCloudClientIdInvalidator>,
    /// Optional callback persisting crash-report acknowledgement in `startup_state.json`.
    pub on_acknowledge_crash_report: Option<CrashAckFn>,
}

/// Configuration for launching [`DoreCore`].
#[derive(Debug, Clone, Default)]
pub struct DoreCoreConfig {
    /// Loaded (or default) user application settings.
    pub initial_settings: AppSettings,
    /// Optional path to `settings.json` for atomic persistence on [`UiCommand::UpdateSettings`].
    pub settings_path: Option<PathBuf>,
    /// Streaming audio engine configuration.
    pub audio_config: AudioEngineConfig,
    /// Optional directory where offline-downloaded tracks are stored.
    pub offline_dir: Option<PathBuf>,
    /// Whether Yandex provider was pre-seeded with a saved token at startup.
    pub has_initial_token: bool,
    /// Safe Mode flag (2+ consecutive startup crashes: skips auto-sync and queue restoration).
    pub safe_mode: bool,
    /// Path to an unacknowledged crash report from a previous run (surfaced in `HealthBanner`).
    pub previous_crash_report: Option<PathBuf>,
    /// Initial diagnostic toasts to display once UI mounts (e.g. DB recovery, keyring fallback).
    pub startup_toasts: Vec<(ToastKind, String)>,
}

/// Live production core runtime implementing [`CoreHandle`].
pub struct DoreCore {
    cmd_tx: mpsc::Sender<UiCommand>,
    internal_tx: mpsc::UnboundedSender<CoreInternalEvent>,
    app_rx: watch::Receiver<AppState>,
    wave_rx: watch::Receiver<WaveState>,
    health_rx: watch::Receiver<ServiceHealth>,
    progress_rx: watch::Receiver<PlaybackProgress>,
    spectrum_rx: watch::Receiver<SpectrumBins>,
    supervisor: Arc<Supervisor>,
    _actor_task: JoinHandle<()>,
}

impl DoreCore {
    /// Spawns the live [`DoreCore`] actor, audio engine, and supervised background services on the
    /// current Tokio runtime.
    pub fn spawn(
        deps: DoreCoreDependencies,
        config: DoreCoreConfig,
    ) -> Result<Self, dore_audio::AudioError> {
        let rt_handle = tokio::runtime::Handle::current();
        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();

        let resolver = Arc::new(StreamResolver::new(
            deps.providers.yandex_music.clone(),
            deps.providers.soundcloud.clone(),
            config.initial_settings.quality,
        ));
        let re_resolver: Arc<dyn StreamReResolver> = resolver.clone();

        let mut audio_config = config.audio_config.clone();
        audio_config.equalizer = equalizer_settings_to_audio(&config.initial_settings.equalizer);
        let (audio, audio_events) = AudioEngineHandle::spawn(
            audio_config,
            deps.providers.net.clone(),
            rt_handle,
            Some(re_resolver),
        )?;

        let mut initial_settings = config.initial_settings.clone();
        initial_settings.cache_used_mb = bytes_to_mb(audio.cache_used_bytes());

        let mut initial_state = AppState {
            auth: if config.has_initial_token {
                AuthStatus::Checking
            } else {
                AuthStatus::SignedOut
            },
            playback: PlaybackStatus::Idle,
            current_track: None,
            active_codec_label: None,
            volume: config.audio_config.initial_volume.clamp(0.0, 1.0),
            muted: false,
            repeat_mode: crate::contract::RepeatMode::Off,
            shuffle: false,
            queue: crate::contract::QueueState::default(),
            search: crate::contract::SearchState::default(),
            library: LibraryState::default(),
            settings: initial_settings,
            toasts: Vec::new(),
            fault_simulation: crate::contract::FaultSimulation::None,
            is_mock_audio: false,
        };

        let mut next_toast_id = 1u64;
        for (kind, msg) in &config.startup_toasts {
            initial_state.toasts.push(ToastMessage {
                id: next_toast_id,
                kind: *kind,
                message: msg.clone(),
            });
            next_toast_id = next_toast_id.saturating_add(1);
        }
        if config.safe_mode {
            initial_state.toasts.push(ToastMessage {
                id: next_toast_id,
                kind: ToastKind::Info,
                message: "Безопасный режим: автосинхронизация и восстановление очереди отключены после повторных сбоев. Можно сбросить кеш в настройках.".to_owned(),
            });
            next_toast_id = next_toast_id.saturating_add(1);
        }

        let initial_wave = WaveState {
            seeds: vec![WaveSeed::OnYourWave],
            vibe_summary: Some("Подстраивается под ваш вкус в реальном времени".to_owned()),
            ..WaveState::default()
        };

        let initial_health = ServiceHealth {
            yandex: if config.has_initial_token {
                ProviderHealth::Healthy
            } else {
                ProviderHealth::AuthRequired
            },
            soundcloud: ProviderHealth::Healthy,
            yandex_server: ServerStatusSnapshot::default(),
            soundcloud_server: ServerStatusSnapshot::default(),
            audio_engine: SubsystemHealth::Ready,
            offline: false,
            safe_mode: config.safe_mode,
            previous_crash_report: config
                .previous_crash_report
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
        };

        let (app_tx, app_rx) = watch::channel(initial_state.clone());
        let (wave_tx, wave_rx) = watch::channel(initial_wave.clone());
        let (health_tx, health_rx) = watch::channel(initial_health.clone());
        let (progress_tx, progress_rx) = watch::channel(PlaybackProgress::default());
        let (spectrum_tx, spectrum_rx) = watch::channel(SpectrumBins::default());

        let supervisor_tx = internal_tx.clone();
        let supervisor = Arc::new(Supervisor::new(Some(Arc::new(move |ev| {
            let _ = supervisor_tx.send(CoreInternalEvent::ServiceStatus(ev));
        }))));

        let (feedback_sender, feedback_rx) = FeedbackSender::channel();
        let sync_engine = LibrarySyncEngine::new(
            deps.storage.clone(),
            deps.providers.yandex_library.clone(),
            deps.providers.yandex_music.clone(),
        );

        // Bridge high-frequency audio telemetry, 60 Hz spectrum, and AudioEvents into actor/watch channels
        spawn_audio_bridges(
            &audio,
            audio_events,
            progress_tx.clone(),
            spectrum_tx.clone(),
            internal_tx.clone(),
        );

        let actor_supervisor = Arc::clone(&supervisor);
        let actor_internal_tx = internal_tx.clone();
        let actor_cmd_tx = cmd_tx.clone();

        let actor_task = tokio::spawn(async move {
            let mut actor = DoreCoreActor::new(
                deps,
                config,
                resolver,
                audio,
                sync_engine,
                feedback_sender,
                actor_supervisor,
                actor_cmd_tx,
                actor_internal_tx,
                initial_state,
                initial_wave,
                initial_health,
                next_toast_id,
                app_tx,
                wave_tx,
                health_tx,
                progress_tx,
                spectrum_tx,
            )
            .await;

            actor.start_supervised_services(feedback_rx).await;
            actor.run(cmd_rx, internal_rx).await;
        });

        Ok(Self {
            cmd_tx,
            internal_tx,
            app_rx,
            wave_rx,
            health_rx,
            progress_rx,
            spectrum_rx,
            supervisor,
            _actor_task: actor_task,
        })
    }

    /// Attaches native OS media controls (e.g. Windows SMTC once the desktop window `HWND` is ready)
    /// and forwards OS media button events directly into [`UiCommand`]s.
    pub fn attach_media_controls(&self, raw_hwnd: Option<isize>) {
        let cmd_tx = self.cmd_tx.clone();
        let controls = PlatformMediaControls::try_new(raw_hwnd, move |cmd| {
            let mapped = match cmd {
                MediaControlCommand::Play => UiCommand::Resume,
                MediaControlCommand::Pause | MediaControlCommand::Stop => UiCommand::Pause,
                MediaControlCommand::Toggle => UiCommand::TogglePlayPause,
                MediaControlCommand::Next => UiCommand::NextTrack,
                MediaControlCommand::Previous => UiCommand::PreviousTrack,
                MediaControlCommand::SeekTo(pos) => UiCommand::Seek(pos),
                MediaControlCommand::SetVolume(vol) => UiCommand::SetVolume(vol),
                MediaControlCommand::SeekByMs(_) => return,
            };
            let _ = cmd_tx.try_send(mapped);
        });
        let _ = self
            .internal_tx
            .send(CoreInternalEvent::AttachMediaControls(controls));
    }

    /// Forces an audio output device reopen at the current playback position (diagnostics & tests).
    pub fn trigger_audio_device_reopen(&self) {
        let _ = self.internal_tx.send(CoreInternalEvent::ReopenAudioDevice);
    }

    /// Gracefully shuts down supervised services and saves playback state.
    pub fn shutdown(&self) {
        let _ = self.internal_tx.send(CoreInternalEvent::GracefulShutdown);
        self.supervisor.shutdown();
    }
}

impl Drop for DoreCore {
    fn drop(&mut self) {
        self.supervisor.shutdown();
    }
}

impl CoreHandle for DoreCore {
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

type WaveBatchOutcome = Result<(Vec<UnifiedTrack>, Option<String>, Option<String>), ProviderError>;

enum CoreInternalEvent {
    AttachMediaControls(PlatformMediaControls),
    Audio(AudioEvent),
    ReopenAudioDevice,
    SearchFinished {
        generation: u64,
        result: Result<SearchResponse, SearchError>,
    },
    AuthFinished {
        token_to_save: Option<SecretToken>,
        result: Result<AccountInfo, ProviderError>,
    },
    StreamResolved {
        generation: u64,
        track: UnifiedTrack,
        start_paused: bool,
        start_position: Duration,
        result: Result<ResolvedStream, ProviderError>,
    },
    PreparedStreamResolved {
        track: UnifiedTrack,
        result: Result<ResolvedStream, ProviderError>,
    },
    LocalTrackLoaded {
        generation: u64,
        track: UnifiedTrack,
        file_path: PathBuf,
        codec_label: String,
        start_paused: bool,
        start_position: Duration,
    },
    OfflineTrackLoaded {
        generation: u64,
        track: UnifiedTrack,
        file_path: PathBuf,
        codec_label: String,
        start_paused: bool,
        start_position: Duration,
    },
    PreparedLocalTrack {
        track: UnifiedTrack,
        file_path: PathBuf,
    },
    LocalFilesImported {
        added: usize,
        skipped: usize,
        first_error: Option<String>,
    },
    PreparedOfflineTrack {
        track: UnifiedTrack,
        file_path: PathBuf,
    },
    OfflineDownloadProgress {
        uri: TrackUri,
        pct: u8,
    },
    OfflineDownloadFinished {
        track: UnifiedTrack,
        quiet: bool,
        result: Result<dore_storage::OfflineDownloadRecord, String>,
    },
    WaveBatchArrived {
        is_start: bool,
        seeds: Vec<WaveSeed>,
        settings: WaveSettings,
        result: WaveBatchOutcome,
    },
    SyncEvents(Vec<SyncEvent>),
    TelemetryTick(PlaybackTelemetry),
    HealthTick,
    ServerProbeTick,
    ServerProbeFinished {
        provider: ProviderKind,
        snapshot: ServerStatusSnapshot,
    },
    PlaylistImported {
        result: Result<dore_domain::ImportedPlaylist, String>,
        custom_title: Option<String>,
    },
    PersistSessionTick,
    ServiceStatus(ServiceStatusEvent),
    FeedbackUnauthorized,
    GracefulShutdown,
}

struct DoreCoreActor {
    net: NetClient,
    yandex_auth: Option<Arc<dyn AuthProvider>>,
    yandex_wave: Option<Arc<dyn RadioWaveProvider>>,
    yandex_playlist_import: Option<Arc<dyn dore_domain::PlaylistImportProvider>>,
    sc_playlist_import: Option<Arc<dyn dore_domain::PlaylistImportProvider>>,
    search: Arc<SearchAggregator>,
    storage: Storage,
    credentials: CredentialStore,
    media_controls: PlatformMediaControls,
    discord_rpc: DiscordRpcHandle,
    proxy_rebuild: Option<ProxyRebuildFn>,
    sc_client_id_getter: Option<SoundCloudClientIdGetter>,
    sc_client_id_invalidator: Option<SoundCloudClientIdInvalidator>,
    on_acknowledge_crash_report: Option<CrashAckFn>,
    safe_mode_active: Arc<AtomicBool>,

    config: DoreCoreConfig,
    resolver: Arc<StreamResolver>,
    audio: AudioEngineHandle,
    sync_engine: LibrarySyncEngine,
    wave_ctrl: Arc<tokio::sync::Mutex<RotorWaveController>>,
    supervisor: Arc<Supervisor>,
    download_semaphore: Arc<tokio::sync::Semaphore>,

    _cmd_tx: mpsc::Sender<UiCommand>,
    internal_tx: mpsc::UnboundedSender<CoreInternalEvent>,

    state: AppState,
    wave: WaveState,
    health: ServiceHealth,
    queue: QueueManager,
    last_position_ms: u64,
    last_duration_ms: u64,

    app_tx: watch::Sender<AppState>,
    wave_tx: watch::Sender<WaveState>,
    health_tx: watch::Sender<ServiceHealth>,
    progress_tx: watch::Sender<PlaybackProgress>,
    spectrum_tx: watch::Sender<SpectrumBins>,

    next_toast_id: u64,
    search_generation: u64,
    play_generation: u64,
    wave_refill_in_flight: bool,
    sync_in_flight: bool,
    active_search_cancel: Option<CancellationToken>,
    active_search_task: Option<JoinHandle<()>>,
    last_persisted_sc_client_id: Option<String>,
}

impl DoreCoreActor {
    #[allow(clippy::too_many_arguments)]
    async fn new(
        deps: DoreCoreDependencies,
        config: DoreCoreConfig,
        resolver: Arc<StreamResolver>,
        audio: AudioEngineHandle,
        sync_engine: LibrarySyncEngine,
        feedback_sender: FeedbackSender,
        supervisor: Arc<Supervisor>,
        cmd_tx: mpsc::Sender<UiCommand>,
        internal_tx: mpsc::UnboundedSender<CoreInternalEvent>,
        initial_state: AppState,
        initial_wave: WaveState,
        initial_health: ServiceHealth,
        next_toast_id: u64,
        app_tx: watch::Sender<AppState>,
        wave_tx: watch::Sender<WaveState>,
        health_tx: watch::Sender<ServiceHealth>,
        progress_tx: watch::Sender<PlaybackProgress>,
        spectrum_tx: watch::Sender<SpectrumBins>,
    ) -> Self {
        // Load or create stable `wave_client_from` identifier in SQLite `PROVIDER_STATE`
        let client_from = match deps
            .storage
            .get_provider_state(WAVE_CLIENT_FROM_KEY.to_owned())
            .await
            .ok()
            .flatten()
        {
            Some(existing) if !existing.is_empty() => existing,
            _ => {
                let generated = format!("dore-desktop-{}", Uuid::new_v4().simple());
                let _ = deps
                    .storage
                    .set_provider_state(WAVE_CLIENT_FROM_KEY.to_owned(), generated.clone())
                    .await;
                generated
            }
        };

        let last_persisted_sc_client_id = deps
            .storage
            .get_provider_state("sc_client_id".to_owned())
            .await
            .ok()
            .flatten();

        let wave_ctrl = Arc::new(tokio::sync::Mutex::new(RotorWaveController::new(
            client_from,
            feedback_sender,
        )));

        let safe_mode_active = Arc::new(AtomicBool::new(config.safe_mode));
        let discord_rpc = DiscordRpcHandle::spawn(
            config.initial_settings.discord_rpc_enabled,
            config.initial_settings.discord_client_id.clone(),
        );

        Self {
            net: deps.providers.net,
            yandex_auth: deps.providers.yandex_auth,
            yandex_wave: deps.providers.yandex_wave,
            yandex_playlist_import: deps.providers.yandex_playlist_import,
            sc_playlist_import: deps.providers.sc_playlist_import,
            search: deps.providers.search,
            storage: deps.storage,
            credentials: deps.credentials,
            media_controls: deps.media_controls,
            discord_rpc,
            proxy_rebuild: deps.proxy_rebuild,
            sc_client_id_getter: deps.sc_client_id_getter,
            sc_client_id_invalidator: deps.sc_client_id_invalidator,
            on_acknowledge_crash_report: deps.on_acknowledge_crash_report,
            safe_mode_active,
            config,
            resolver,
            audio,
            sync_engine,
            wave_ctrl,
            supervisor,
            download_semaphore: Arc::new(tokio::sync::Semaphore::new(2)),
            _cmd_tx: cmd_tx,
            internal_tx,
            state: initial_state,
            wave: initial_wave,
            health: initial_health,
            queue: QueueManager::new(),
            last_position_ms: 0,
            last_duration_ms: 0,
            app_tx,
            wave_tx,
            health_tx,
            progress_tx,
            spectrum_tx,
            next_toast_id,
            search_generation: 0,
            play_generation: 0,
            wave_refill_in_flight: false,
            sync_in_flight: false,
            active_search_cancel: None,
            active_search_task: None,
            last_persisted_sc_client_id,
        }
    }

    async fn start_supervised_services(
        &mut self,
        feedback_rx: mpsc::UnboundedReceiver<QueuedFeedback>,
    ) {
        // 1. Supervised Rotor FeedbackSender worker
        let feedback_rx_slot = Arc::new(Mutex::new(Some(feedback_rx)));
        let fb_provider = self.yandex_wave.clone();
        let fb_unauth_tx = self.internal_tx.clone();
        self.supervisor
            .spawn_service("feedback-sender", move |cancel| {
                let slot = Arc::clone(&feedback_rx_slot);
                let prov = fb_provider.clone();
                let unauth_tx = fb_unauth_tx.clone();
                async move {
                    let rx_opt = slot.lock().ok().and_then(|mut g| g.take());
                    if let Some(rx) = rx_opt {
                        run_feedback_worker(
                            rx,
                            prov,
                            Some(Arc::new(move || {
                                let _ = unauth_tx.send(CoreInternalEvent::FeedbackUnauthorized);
                            })),
                            cancel,
                        )
                        .await;
                    } else {
                        cancel.cancelled().await;
                    }
                }
            })
            .await;

        // 2. Supervised periodic LibrarySync + Outbox + Daily Backup worker
        let sync_engine = self.sync_engine.clone();
        let storage_for_backup = self.storage.clone();
        let sync_tx = self.internal_tx.clone();
        let safe_mode_flag = Arc::clone(&self.safe_mode_active);
        self.supervisor
            .spawn_service("library-sync", move |cancel| {
                let engine = sync_engine.clone();
                let storage = storage_for_backup.clone();
                let tx = sync_tx.clone();
                let safe_flag = Arc::clone(&safe_mode_flag);
                async move {
                    let mut outbox_tick = tokio::time::interval(Duration::from_secs(15));
                    let mut full_sync_tick = tokio::time::interval(CLOUD_SYNC_INTERVAL);
                    // Skip immediate first tick (startup triggers explicit sync after auth validation)
                    outbox_tick.tick().await;
                    full_sync_tick.tick().await;

                    loop {
                        tokio::select! {
                            () = cancel.cancelled() => break,
                            _ = outbox_tick.tick() => {
                                if !safe_flag.load(Ordering::Acquire) {
                                    let evs = engine.process_outbox_once().await;
                                    if !evs.is_empty() {
                                        let _ = tx.send(CoreInternalEvent::SyncEvents(evs));
                                    }
                                }
                            }
                            _ = full_sync_tick.tick() => {
                                if !safe_flag.load(Ordering::Acquire) {
                                    let evs = engine.sync_all_from_cloud().await;
                                    if !evs.is_empty() {
                                        let _ = tx.send(CoreInternalEvent::SyncEvents(evs));
                                    }
                                    let _ = storage.maybe_run_daily_backup().await;
                                }
                            }
                        }
                    }
                }
            })
            .await;

        // 3. Supervised Health Monitor + Periodic Session Persistence worker
        let monitor_tx = self.internal_tx.clone();
        self.supervisor
            .spawn_service("health-and-session-monitor", move |cancel| {
                let tx = monitor_tx.clone();
                async move {
                    let mut health_tick = tokio::time::interval(Duration::from_secs(2));
                    let mut persist_tick = tokio::time::interval(Duration::from_secs(15));
                    let mut probe_tick = tokio::time::interval(SERVER_PROBE_INTERVAL);
                    health_tick.tick().await;
                    persist_tick.tick().await;
                    probe_tick.tick().await;
                    loop {
                        tokio::select! {
                            () = cancel.cancelled() => break,
                            _ = health_tick.tick() => {
                                let _ = tx.send(CoreInternalEvent::HealthTick);
                            }
                            _ = persist_tick.tick() => {
                                let _ = tx.send(CoreInternalEvent::PersistSessionTick);
                            }
                            _ = probe_tick.tick() => {
                                let _ = tx.send(CoreInternalEvent::ServerProbeTick);
                            }
                        }
                    }
                }
            })
            .await;
    }

    async fn run(
        &mut self,
        mut cmd_rx: mpsc::Receiver<UiCommand>,
        mut internal_rx: mpsc::UnboundedReceiver<CoreInternalEvent>,
    ) {
        // Hydrate initial local SQLite library immediately (local-first!)
        self.reload_library_from_storage().await;

        // Restore previous queue & playback position unless in Safe Mode (C5)
        if !self.config.safe_mode {
            self.restore_saved_playback_session().await;
        }

        // Validate saved Yandex token on startup (unless signed out)
        if self.config.has_initial_token {
            self.spawn_validate_session(None);
        }

        // Probe Yandex & SoundCloud server reachability and RTT latency on startup
        self.spawn_server_health_probes();

        self.publish_all();

        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        self.discord_rpc.shutdown();
                        self.persist_playback_session().await;
                        break;
                    };
                    self.handle_ui_command(cmd).await;
                }
                internal = internal_rx.recv() => {
                    let Some(ev) = internal else {
                        self.discord_rpc.shutdown();
                        break;
                    };
                    if matches!(ev, CoreInternalEvent::GracefulShutdown) {
                        self.discord_rpc.shutdown();
                        self.persist_playback_session().await;
                        break;
                    }
                    self.handle_internal_event(ev).await;
                }
            }
        }
    }

    // ========================================================================
    // UiCommand Dispatch
    // ========================================================================

    async fn handle_ui_command(&mut self, cmd: UiCommand) {
        match cmd {
            UiCommand::PlayTrack {
                track,
                context_queue,
                start_index,
            } => {
                if self.wave.active {
                    self.stop_wave_internal().await;
                }
                self.queue
                    .play_track_in_context(track, context_queue, start_index);
                self.state.queue = self.queue.snapshot();
                self.load_current_queue_track(false, Duration::ZERO);
            }
            UiCommand::PlayQueueIndex(idx) => {
                if self.queue.select_index(idx).is_some() {
                    self.state.queue = self.queue.snapshot();
                    self.load_current_queue_track(false, Duration::ZERO);
                }
            }
            UiCommand::TogglePlayPause => match self.state.playback {
                PlaybackStatus::Playing | PlaybackStatus::Buffering => {
                    self.pause_playback().await;
                }
                PlaybackStatus::Paused => {
                    self.resume_playback();
                }
                PlaybackStatus::Idle | PlaybackStatus::Error(_) => {
                    self.queue.reset_failures();
                    if self.queue.current_track().is_some() {
                        self.load_current_queue_track(
                            false,
                            Duration::from_millis(self.last_position_ms),
                        );
                    }
                }
                PlaybackStatus::Loading => {}
            },
            UiCommand::Pause => {
                self.pause_playback().await;
            }
            UiCommand::Resume => {
                self.resume_playback();
            }
            UiCommand::NextTrack => {
                self.skip_to_next_track(true).await;
            }
            UiCommand::PreviousTrack => {
                if self.last_position_ms > 3_000 {
                    self.audio.seek(Duration::ZERO);
                    self.last_position_ms = 0;
                    self.publish_progress();
                } else if self.queue.step_previous().is_some() {
                    self.state.queue = self.queue.snapshot();
                    self.load_current_queue_track(false, Duration::ZERO);
                } else {
                    self.audio.seek(Duration::ZERO);
                }
            }
            UiCommand::Seek(pos) => {
                self.audio.seek(pos);
                self.last_position_ms = u64::try_from(pos.as_millis()).unwrap_or(0);
                self.publish_progress();
                self.update_media_playback_state();
            }
            UiCommand::SetVolume(vol) => {
                let clamped = vol.clamp(0.0, 1.0);
                self.state.volume = clamped;
                if clamped > 0.0 && self.state.muted {
                    self.state.muted = false;
                    self.audio.set_muted(false);
                }
                self.audio.set_volume(clamped);
                self.publish_app();
            }
            UiCommand::ToggleMute => {
                self.state.muted = !self.state.muted;
                self.audio.set_muted(self.state.muted);
                self.publish_app();
            }
            UiCommand::SetRepeatMode(mode) => {
                self.queue.set_repeat_mode(mode);
                self.state.repeat_mode = mode;
                self.audio.clear_prepared_next();
                self.publish_app();
            }
            UiCommand::ToggleShuffle => {
                self.state.shuffle = self.queue.toggle_shuffle();
                self.audio.clear_prepared_next();
                self.publish_app();
            }
            UiCommand::AddToQueueNext(track) => {
                self.queue.add_next(track.clone());
                self.state.queue = self.queue.snapshot();
                self.audio.clear_prepared_next();
                self.push_toast(ToastKind::Info, format!("Далее в очереди: {}", track.title));
                self.publish_app();
            }
            UiCommand::AddToQueueEnd(track) => {
                self.queue.add_end(track.clone());
                self.state.queue = self.queue.snapshot();
                self.push_toast(
                    ToastKind::Info,
                    format!("Добавлено в очередь: {}", track.title),
                );
                self.publish_app();
            }
            UiCommand::RemoveFromQueue(idx) => {
                let removed_active = self.queue.remove(idx);
                self.state.queue = self.queue.snapshot();
                self.audio.clear_prepared_next();
                if removed_active {
                    if self.queue.current_track().is_some() {
                        self.load_current_queue_track(false, Duration::ZERO);
                    } else {
                        self.audio.stop();
                        self.state.current_track = None;
                        self.state.playback = PlaybackStatus::Idle;
                        self.state.active_codec_label = None;
                    }
                }
                self.publish_app();
            }
            UiCommand::ReorderQueue { from, to } => {
                self.queue.reorder(from, to);
                self.state.queue = self.queue.snapshot();
                self.audio.clear_prepared_next();
                self.publish_app();
            }
            UiCommand::ClearQueue => {
                self.queue.clear();
                self.state.queue = self.queue.snapshot();
                self.audio.clear_prepared_next();
                if self.wave.active {
                    self.stop_wave_internal().await;
                }
                self.publish_app();
            }

            // --- My Wave ("Моя волна") ---
            UiCommand::StartWave { seeds, settings } => {
                self.start_real_wave(seeds, settings);
            }
            UiCommand::StartDemoWave { settings } => {
                if self.state.auth.is_authenticated() && self.yandex_wave.is_some() {
                    self.start_real_wave(vec![WaveSeed::OnYourWave], settings);
                } else {
                    self.start_local_demo_wave(settings).await;
                }
            }
            UiCommand::StopWave => {
                self.stop_wave_internal().await;
            }
            UiCommand::UpdateWaveSettings(settings) => {
                self.wave.settings = settings.clone();
                self.wave.vibe_summary = Some(format_wave_vibe_summary(&settings));
                {
                    let mut guard = self.wave_ctrl.lock().await;
                    guard.set_settings(settings.clone());
                }
                self.publish_wave();
                if self.wave.active && !self.wave.demo_mode {
                    let seeds = self.wave.seeds.clone();
                    self.start_real_wave(seeds, settings);
                }
            }
            UiCommand::WaveDislikeCurrent => {
                if let Some(cur) = self.queue.current_track().cloned() {
                    let fb = {
                        let mut guard = self.wave_ctrl.lock().await;
                        guard.notify_dislike(cur.native_id())
                    };
                    if let Some(desc) = fb {
                        self.wave.last_feedback = Some(desc);
                        self.publish_wave();
                    }
                    self.push_toast(ToastKind::Info, format!("Скрыто из волны: {}", cur.title));
                    self.skip_to_next_track(true).await;
                }
            }
            UiCommand::WaveLoadMore => {
                self.request_wave_refill_if_needed(true);
            }

            // --- Unified Search ---
            UiCommand::Search { query, scope } => {
                self.handle_search_command(query, scope);
            }
            UiCommand::CancelSearch => {
                self.search_generation = self.search_generation.saturating_add(1);
                if let Some(cancel) = self.active_search_cancel.take() {
                    cancel.cancel();
                }
                if let Some(h) = self.active_search_task.take() {
                    h.abort();
                }
                if self.state.search.status == LoadStatus::Loading {
                    self.state.search.status = LoadStatus::Idle;
                    self.publish_app();
                }
            }
            UiCommand::ClearSearch => {
                self.search_generation = self.search_generation.saturating_add(1);
                if let Some(cancel) = self.active_search_cancel.take() {
                    cancel.cancel();
                }
                if let Some(h) = self.active_search_task.take() {
                    h.abort();
                }
                self.state.search = crate::contract::SearchState {
                    scope: self.state.search.scope,
                    ..crate::contract::SearchState::default()
                };
                self.publish_app();
            }

            // --- Authentication ---
            UiCommand::LoginWithToken(token) => {
                self.state.auth = AuthStatus::Checking;
                self.publish_app();
                self.spawn_validate_session(Some(token));
            }
            UiCommand::ValidateSession => {
                self.state.auth = AuthStatus::Checking;
                self.publish_app();
                self.spawn_validate_session(None);
            }
            UiCommand::Logout => {
                if let Some(auth) = &self.yandex_auth {
                    let _ = auth.logout().await;
                }
                let _ = self.credentials.delete_yandex_token();
                let _ = self.storage.clear_yandex_cloud_data().await;
                self.resolver.clear_cache();
                self.resolver.set_yandex_has_plus(false);
                if self.wave.active && !self.wave.demo_mode {
                    self.stop_wave_internal().await;
                }
                self.state.auth = AuthStatus::SignedOut;
                self.health.yandex = ProviderHealth::AuthRequired;
                self.reload_library_from_storage().await;
                self.push_toast(
                    ToastKind::Info,
                    "Вы вышли из аккаунта Яндекс Музыки".to_owned(),
                );
                self.publish_all();
            }

            // --- Library & Playlists ---
            UiCommand::RefreshLibrary => {
                self.reload_library_from_storage().await;
                if self.state.auth.is_authenticated() {
                    self.trigger_cloud_sync();
                }
            }
            UiCommand::ToggleLike(track) => {
                match self.storage.toggle_like_optimistic(track.clone()).await {
                    Ok(now_liked) => {
                        if now_liked && self.wave.active && track.provider() == ProviderKind::Yandex
                        {
                            let fb = {
                                let mut guard = self.wave_ctrl.lock().await;
                                guard.notify_like(track.native_id())
                            };
                            if let Some(desc) = fb {
                                self.wave.last_feedback = Some(desc);
                                self.publish_wave();
                            }
                        }
                        self.reload_library_from_storage().await;
                        self.publish_app();
                        if track.provider() == ProviderKind::Yandex
                            && self.state.auth.is_authenticated()
                        {
                            self.trigger_outbox_flush();
                        }
                    }
                    Err(err) => {
                        self.push_toast(
                            ToastKind::Error,
                            format!("Ошибка сохранения лайка: {err}"),
                        );
                        self.publish_app();
                    }
                }
            }
            UiCommand::OpenPlaylist(playlist_id) => {
                self.open_playlist(playlist_id).await;
            }
            UiCommand::CreateHybridPlaylist { title, description } => {
                match self
                    .storage
                    .create_hybrid_playlist(title, description)
                    .await
                {
                    Ok(summary) => {
                        self.reload_library_from_storage().await;
                        self.push_toast(
                            ToastKind::Success,
                            format!("Создан гибридный плейлист «{}»", summary.title),
                        );
                        self.publish_app();
                    }
                    Err(err) => {
                        self.push_toast(ToastKind::Error, err.to_string());
                        self.publish_app();
                    }
                }
            }
            UiCommand::CloneCloudToHybrid { playlist_id } => {
                match self.storage.clone_cloud_to_hybrid(playlist_id).await {
                    Ok(cloned) => {
                        self.reload_library_from_storage().await;
                        self.state.library.active_playlist = Some(ActivePlaylistState {
                            playlist_id: cloned.summary.id.clone(),
                            status: LoadStatus::Ready,
                            playlist: Some(cloned.clone()),
                        });
                        self.push_toast(
                            ToastKind::Success,
                            format!("Создана гибридная копия «{}»", cloned.summary.title),
                        );
                        self.publish_app();
                    }
                    Err(err) => {
                        self.push_toast(
                            ToastKind::Error,
                            format!("Не удалось скопировать плейлист: {err}"),
                        );
                        self.publish_app();
                    }
                }
            }
            UiCommand::DeleteHybridPlaylist { playlist_id } => {
                match self
                    .storage
                    .delete_hybrid_playlist(playlist_id.clone())
                    .await
                {
                    Ok(true) => {
                        if self
                            .state
                            .library
                            .active_playlist
                            .as_ref()
                            .is_some_and(|a| a.playlist_id == playlist_id)
                        {
                            self.state.library.active_playlist = None;
                        }
                        self.reload_library_from_storage().await;
                        self.push_toast(ToastKind::Info, "Гибридный плейлист удалён".to_owned());
                        self.publish_app();
                    }
                    Ok(false) => {
                        self.push_toast(
                            ToastKind::Error,
                            "Можно удалять только локальные гибридные плейлисты".to_owned(),
                        );
                        self.publish_app();
                    }
                    Err(err) => {
                        self.push_toast(ToastKind::Error, err.to_string());
                        self.publish_app();
                    }
                }
            }
            UiCommand::AddTrackToPlaylist { playlist_id, track } => {
                match self
                    .storage
                    .add_track_to_playlist(playlist_id.clone(), track.clone())
                    .await
                {
                    Ok(updated) => {
                        let is_cloud =
                            updated.summary.origin == dore_domain::PlaylistOrigin::YandexCloud;
                        self.update_active_playlist_if_matching(updated);
                        self.reload_library_from_storage().await;
                        self.push_toast(
                            ToastKind::Success,
                            format!("Трек «{}» добавлен в плейлист", track.title),
                        );
                        self.publish_app();
                        if is_cloud && self.state.auth.is_authenticated() {
                            self.trigger_outbox_flush();
                        }
                    }
                    Err(err) => {
                        self.push_toast(ToastKind::Error, err.to_string());
                        self.publish_app();
                    }
                }
            }
            UiCommand::RemoveTrackFromPlaylist { playlist_id, index } => {
                match self
                    .storage
                    .remove_track_from_playlist(playlist_id.clone(), index)
                    .await
                {
                    Ok(updated) => {
                        let is_cloud =
                            updated.summary.origin == dore_domain::PlaylistOrigin::YandexCloud;
                        self.update_active_playlist_if_matching(updated);
                        self.reload_library_from_storage().await;
                        self.publish_app();
                        if is_cloud && self.state.auth.is_authenticated() {
                            self.trigger_outbox_flush();
                        }
                    }
                    Err(err) => {
                        self.push_toast(ToastKind::Error, err.to_string());
                        self.publish_app();
                    }
                }
            }
            UiCommand::ReorderPlaylistTrack {
                playlist_id,
                from,
                to,
            } => {
                match self
                    .storage
                    .reorder_hybrid_playlist_track(playlist_id, from, to)
                    .await
                {
                    Ok(updated) => {
                        self.update_active_playlist_if_matching(updated);
                        self.publish_app();
                    }
                    Err(err) => {
                        self.push_toast(ToastKind::Error, err.to_string());
                        self.publish_app();
                    }
                }
            }
            UiCommand::GenerateStressPlaylist { count } => {
                self.generate_stress_playlist(count.clamp(100, 5_000)).await;
            }
            UiCommand::ImportPlaylistByUrl { url, custom_title } => {
                self.start_playlist_import(url, custom_title);
            }
            UiCommand::ImportLocalFiles { paths } => {
                self.spawn_import_local_files(paths);
            }
            UiCommand::RemoveLocalTrack(uri) => {
                match self.storage.remove_local_track(uri).await {
                    Ok(true) => {
                        self.reload_library_from_storage().await;
                        self.push_toast(ToastKind::Info, "Локальный трек удалён из библиотеки".to_owned());
                        self.publish_app();
                    }
                    Ok(false) => {}
                    Err(err) => {
                        self.push_toast(ToastKind::Error, err.to_string());
                        self.publish_app();
                    }
                }
            }
            UiCommand::DownloadTrackOffline(track) => {
                self.enqueue_offline_download(track, false);
            }
            UiCommand::DownloadPlaylistOffline(playlist_id) => {
                self.download_playlist_offline(playlist_id).await;
            }
            UiCommand::RemoveOfflineTrack(uri) => {
                match self.storage.delete_offline_download(uri).await {
                    Ok(Some(path)) => {
                        let _ = tokio::fs::remove_file(path).await;
                        self.reload_library_from_storage().await;
                        self.push_toast(ToastKind::Info, "Офлайн-загрузка удалена".to_owned());
                        self.publish_app();
                    }
                    Ok(None) => {}
                    Err(err) => {
                        self.push_toast(ToastKind::Error, err.to_string());
                        self.publish_app();
                    }
                }
            }
            UiCommand::ClearAllOfflineDownloads => {
                match self.storage.clear_all_offline_downloads().await {
                    Ok(paths) => {
                        for p in paths {
                            let _ = tokio::fs::remove_file(p).await;
                        }
                        self.reload_library_from_storage().await;
                        self.push_toast(
                            ToastKind::Info,
                            "Все офлайн-загрузки удалены".to_owned(),
                        );
                        self.publish_app();
                    }
                    Err(err) => {
                        self.push_toast(ToastKind::Error, err.to_string());
                        self.publish_app();
                    }
                }
            }

            // --- Settings, Lifecycle & Diagnostics ---
            UiCommand::UpdateSettings(next) => {
                self.apply_updated_settings(next).await;
            }
            UiCommand::ClearAudioCache => {
                self.audio.clear_cache();
                self.state.settings.cache_used_mb = 0;
                self.push_toast(ToastKind::Success, "Аудио-кеш очищен".to_owned());
                self.publish_app();
            }
            UiCommand::SetWindowVisible(visible) => {
                self.audio.set_window_visible(visible);
            }
            UiCommand::DismissToast(id) => {
                self.state.toasts.retain(|t| t.id != id);
                self.publish_app();
            }
            UiCommand::RetryProvider(provider) => {
                self.net.reset_circuit_breaker(provider);
                self.audio.wake_prefetch();
                match provider {
                    ProviderKind::Yandex => {
                        self.health.offline = false;
                        if matches!(self.health.yandex, ProviderHealth::Degraded(_)) {
                            self.health.yandex = ProviderHealth::Healthy;
                        }
                        self.publish_health();
                        self.spawn_validate_session(None);
                    }
                    ProviderKind::SoundCloud => {
                        self.health.offline = false;
                        self.health.soundcloud = ProviderHealth::Healthy;
                        self.publish_health();
                        if let Some(inv) = &self.sc_client_id_invalidator {
                            let inv_bg = Arc::clone(inv);
                            tokio::spawn(async move {
                                (inv_bg)().await;
                            });
                        }
                    }
                    ProviderKind::Local => {}
                }
                // If playback halted on an error, retry loading the current track from its saved offset
                if matches!(self.state.playback, PlaybackStatus::Error(_))
                    && self
                        .queue
                        .current_track()
                        .is_some_and(|t| t.provider() == provider)
                {
                    self.queue.reset_failures();
                    self.load_current_queue_track(
                        false,
                        Duration::from_millis(self.last_position_ms),
                    );
                }
            }
            UiCommand::DismissCrashReport => {
                let prev = self.health.previous_crash_report.take().map(PathBuf::from);
                if let Some(ack) = &self.on_acknowledge_crash_report {
                    (ack)(prev);
                }
                self.publish_health();
            }
            UiCommand::ExitSafeMode => {
                self.safe_mode_active.store(false, Ordering::Release);
                self.health.safe_mode = false;
                self.push_toast(
                    ToastKind::Success,
                    "Безопасный режим отключён; автосинхронизация снова активна".to_owned(),
                );
                self.publish_all();
                if self.state.auth.is_authenticated() {
                    self.trigger_cloud_sync();
                }
            }
            UiCommand::CheckServerHealth => {
                self.spawn_server_health_probes();
            }
            UiCommand::SetFaultSimulation(_) => {
                // Intentionally a no-op in production runtime (`is_mock_audio == false`)
            }
        }
    }

    // ========================================================================
    // Internal Events & Audio Events
    // ========================================================================

    async fn handle_internal_event(&mut self, event: CoreInternalEvent) {
        match event {
            CoreInternalEvent::AttachMediaControls(controls) => {
                self.media_controls = controls;
                self.update_media_metadata();
                self.update_media_playback_state();
            }
            CoreInternalEvent::Audio(audio_ev) => {
                self.handle_audio_event(audio_ev).await;
            }
            CoreInternalEvent::ReopenAudioDevice => {
                self.audio.reopen_output_device();
            }
            CoreInternalEvent::SearchFinished { generation, result } => {
                if generation != self.search_generation {
                    return;
                }
                match result {
                    Ok(resp) => {
                        self.state.search.hits = resp.hits;
                        self.state.search.providers = resp.providers;
                        self.state.search.status = LoadStatus::Ready;
                        self.persist_sc_client_id_if_changed().await;
                    }
                    Err(SearchError::Cancelled) => {
                        self.state.search.status = LoadStatus::Idle;
                    }
                }
                self.publish_app();
            }
            CoreInternalEvent::AuthFinished {
                token_to_save,
                result,
            } => match result {
                Ok(account) => {
                    let has_plus = account.has_plus;
                    self.resolver.set_yandex_has_plus(has_plus);
                    if let Some(tok) = token_to_save {
                        let save_res = self.credentials.save_yandex_token(&tok);
                        if let Some(warn) = save_res.warning {
                            self.push_toast(ToastKind::Info, warn);
                        }
                    }
                    self.state.auth = AuthStatus::Authenticated(account.clone());
                    self.health.yandex = ProviderHealth::Healthy;
                    self.health.offline = false;
                    if !has_plus {
                        self.push_toast(
                                ToastKind::Info,
                                "Подписка Яндекс Плюс не найдена: FLAC отключён, используется 320 kbps.".to_owned(),
                            );
                    }
                    self.publish_all();
                    if !self.safe_mode_active.load(Ordering::Acquire) {
                        self.trigger_cloud_sync();
                    }
                }
                Err(ProviderError::Unauthorized) => {
                    let previous = self.state.auth.account().cloned();
                    self.state.auth = if previous.is_some() || self.config.has_initial_token {
                        AuthStatus::Expired { previous }
                    } else {
                        AuthStatus::SignedOut
                    };
                    self.health.yandex = ProviderHealth::AuthRequired;
                    self.push_toast(
                        ToastKind::Error,
                        "Сессия Яндекс Музыки недействительна — войдите снова".to_owned(),
                    );
                    self.publish_all();
                }
                Err(err) => {
                    if matches!(err, ProviderError::Network(_) | ProviderError::Timeout) {
                        self.health.yandex = ProviderHealth::Degraded(err.to_string());
                    }
                    if matches!(self.state.auth, AuthStatus::Checking) {
                        self.state.auth = AuthStatus::SignedOut;
                    }
                    self.push_toast(ToastKind::Error, format!("Ошибка проверки входа: {err}"));
                    self.publish_all();
                }
            },
            CoreInternalEvent::StreamResolved {
                generation,
                track,
                start_paused,
                start_position,
                result,
            } => {
                if generation != self.play_generation {
                    return;
                }
                match result {
                    Ok(stream) => {
                        let codec_label = format_codec_label(&stream);
                        let effective_loudness = stream.loudness.or(track.loudness);
                        self.state.active_codec_label = Some(codec_label);
                        self.state.current_track = Some(track.clone());
                        self.publish_app();
                        self.persist_sc_client_id_if_changed().await;

                        self.audio.load_and_play(
                            TrackLoadRequest {
                                track_uri: track.uri.clone(),
                                source: AudioInputSource::Resolved(stream),
                                duration_hint: (track.duration_ms > 0)
                                    .then(|| Duration::from_millis(track.duration_ms)),
                                loudness: effective_loudness,
                            },
                            start_paused,
                            start_position,
                        );
                    }
                    Err(ProviderError::Unauthorized) => {
                        self.mark_yandex_auth_required();
                        self.handle_track_failure(&track, "требуется вход в Яндекс Музыку")
                            .await;
                    }
                    Err(err) => {
                        self.handle_track_failure(&track, &err.to_string()).await;
                    }
                }
            }
            CoreInternalEvent::PreparedStreamResolved { track, result } => match result {
                Ok(stream) => {
                    let effective_loudness = stream.loudness.or(track.loudness);
                    self.audio.prepare_next(TrackLoadRequest {
                        track_uri: track.uri.clone(),
                        source: AudioInputSource::Resolved(stream),
                        duration_hint: (track.duration_ms > 0)
                            .then(|| Duration::from_millis(track.duration_ms)),
                        loudness: effective_loudness,
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        track = %track.uri,
                        error = %err,
                        "15s preload resolution failed even after quality fallback"
                    );
                    self.queue.clear_prepared_marker();
                }
            },
            CoreInternalEvent::LocalTrackLoaded {
                generation,
                track,
                file_path,
                codec_label,
                start_paused,
                start_position,
            } => {
                if generation != self.play_generation {
                    return;
                }
                if !file_path.is_file() {
                    self.handle_track_failure(&track, "Локальный файл не найден на диске")
                        .await;
                    return;
                }
                let ext = file_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase);
                self.state.active_codec_label = Some(if codec_label.is_empty() {
                    "ЛОК".to_owned()
                } else {
                    format!("ЛОК · {codec_label}")
                });
                self.publish_app();
                self.audio.load_and_play(
                    TrackLoadRequest {
                        track_uri: track.uri.clone(),
                        source: AudioInputSource::LocalFile {
                            path: file_path,
                            container_hint: None,
                            extension_hint: ext,
                        },
                        duration_hint: (track.duration_ms > 0)
                            .then(|| Duration::from_millis(track.duration_ms)),
                        loudness: track.loudness,
                    },
                    start_paused,
                    start_position,
                );
            }
            CoreInternalEvent::OfflineTrackLoaded {
                generation,
                track,
                file_path,
                codec_label,
                start_paused,
                start_position,
            } => {
                if generation != self.play_generation {
                    return;
                }
                let ext = file_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase);
                self.state.active_codec_label = Some(if codec_label.is_empty() {
                    "ОФЛАЙН".to_owned()
                } else {
                    format!("ОФЛАЙН · {codec_label}")
                });
                self.publish_app();
                self.audio.load_and_play(
                    TrackLoadRequest {
                        track_uri: track.uri.clone(),
                        source: AudioInputSource::LocalFile {
                            path: file_path,
                            container_hint: None,
                            extension_hint: ext,
                        },
                        duration_hint: (track.duration_ms > 0)
                            .then(|| Duration::from_millis(track.duration_ms)),
                        loudness: track.loudness,
                    },
                    start_paused,
                    start_position,
                );
            }
            CoreInternalEvent::PreparedLocalTrack { track, file_path } => {
                if !file_path.is_file() {
                    self.queue.clear_prepared_marker();
                    return;
                }
                let ext = file_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase);
                self.audio.prepare_next(TrackLoadRequest {
                    track_uri: track.uri.clone(),
                    source: AudioInputSource::LocalFile {
                        path: file_path,
                        container_hint: None,
                        extension_hint: ext,
                    },
                    duration_hint: (track.duration_ms > 0)
                        .then(|| Duration::from_millis(track.duration_ms)),
                    loudness: track.loudness,
                });
            }
            CoreInternalEvent::PreparedOfflineTrack { track, file_path } => {
                let ext = file_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase);
                self.audio.prepare_next(TrackLoadRequest {
                    track_uri: track.uri.clone(),
                    source: AudioInputSource::LocalFile {
                        path: file_path,
                        container_hint: None,
                        extension_hint: ext,
                    },
                    duration_hint: (track.duration_ms > 0)
                        .then(|| Duration::from_millis(track.duration_ms)),
                    loudness: track.loudness,
                });
            }
            CoreInternalEvent::LocalFilesImported {
                added,
                skipped,
                first_error,
            } => {
                self.reload_library_from_storage().await;
                if added > 0 {
                    let msg = if skipped > 0 {
                        format!("Добавлено локальных треков: {added} (пропущено: {skipped})")
                    } else {
                        format!("Добавлено локальных треков: {added}")
                    };
                    self.push_toast(ToastKind::Success, msg);
                } else if let Some(err) = first_error {
                    self.push_toast(
                        ToastKind::Error,
                        format!("Не удалось добавить локальные треки: {err}"),
                    );
                } else {
                    self.push_toast(
                        ToastKind::Info,
                        "Поддерживаемые аудиофайлы не найдены".to_owned(),
                    );
                }
                self.publish_app();
            }
            CoreInternalEvent::OfflineDownloadProgress { uri, pct } => {
                self.state.library.downloading_uris.insert(uri, pct);
                self.publish_app();
            }
            CoreInternalEvent::OfflineDownloadFinished {
                track,
                quiet,
                result,
            } => {
                self.state.library.downloading_uris.remove(&track.uri);
                match result {
                    Ok(record) => {
                        if let Err(err) = self
                            .storage
                            .upsert_offline_download(track.clone(), record)
                            .await
                        {
                            self.push_toast(ToastKind::Error, err.to_string());
                        } else {
                            self.reload_library_from_storage().await;
                            if !quiet {
                                self.push_toast(
                                    ToastKind::Success,
                                    format!("Скачан офлайн: {}", track.title),
                                );
                            }
                        }
                    }
                    Err(err) => {
                        self.push_toast(
                            ToastKind::Error,
                            format!("Ошибка скачивания «{}»: {err}", track.title),
                        );
                    }
                }
                self.publish_app();
            }
            CoreInternalEvent::WaveBatchArrived {
                is_start,
                seeds,
                settings,
                result,
            } => {
                self.wave_refill_in_flight = false;
                match result {
                    Ok((tracks, session_id, batch_id)) => {
                        self.wave.active = true;
                        self.wave.demo_mode = false;
                        self.wave.status = LoadStatus::Ready;
                        self.wave.seeds = seeds;
                        self.wave.settings = settings.clone();
                        self.wave.session_id = session_id;
                        self.wave.current_batch_id = batch_id;
                        self.wave.vibe_summary = Some(format_wave_vibe_summary(&settings));

                        if is_start {
                            self.queue.start_wave_queue(tracks);
                            self.state.queue = self.queue.snapshot();
                            self.wave.upcoming_count = self.queue.upcoming_count();
                            self.publish_all();
                            self.load_current_queue_track(false, Duration::ZERO);
                        } else {
                            let was_idle = matches!(
                                self.state.playback,
                                PlaybackStatus::Paused | PlaybackStatus::Idle
                            ) && self.queue.upcoming_count() == 0;
                            self.queue.append_wave_tracks(tracks);
                            self.state.queue = self.queue.snapshot();
                            self.wave.upcoming_count = self.queue.upcoming_count();
                            self.publish_all();
                            if was_idle && self.queue.advance_next(false).is_some() {
                                self.state.queue = self.queue.snapshot();
                                self.load_current_queue_track(false, Duration::ZERO);
                            }
                        }
                    }
                    Err(ProviderError::Unauthorized) => {
                        self.wave.status = LoadStatus::AuthRequired;
                        self.mark_yandex_auth_required();
                        self.publish_wave();
                    }
                    Err(err) => {
                        let msg = format!("Не удалось загрузить продолжение волны: {err}");
                        self.wave.status = LoadStatus::Error(msg.clone());
                        if is_start || self.queue.upcoming_count() == 0 {
                            self.audio.pause();
                            self.state.playback = PlaybackStatus::Paused;
                            self.push_toast(ToastKind::Error, msg);
                        }
                        self.publish_all();
                    }
                }
            }
            CoreInternalEvent::SyncEvents(events) => {
                self.sync_in_flight = false;
                let mut need_reload = false;
                for ev in events {
                    match ev {
                        SyncEvent::LibraryUpdated => need_reload = true,
                        SyncEvent::YandexAuthRequired => self.mark_yandex_auth_required(),
                        SyncEvent::PlaylistSyncFailed { message, .. }
                        | SyncEvent::OutboxFailed { message } => {
                            self.push_toast(ToastKind::Error, message);
                        }
                        SyncEvent::ProviderDegraded(msg) => {
                            self.health.yandex = ProviderHealth::Degraded(msg);
                        }
                    }
                }
                if need_reload {
                    self.reload_library_from_storage().await;
                }
                self.publish_all();
            }
            CoreInternalEvent::TelemetryTick(tel) => {
                // Ignore idle audio engine ticks (`duration_ms == 0 && !is_playing`) so restored
                // paused sessions or pre-load seeks never get overwritten with 0 ms.
                if tel.duration_ms > 0 || tel.is_playing {
                    self.last_position_ms = tel.position_ms;
                    if tel.duration_ms > 0 {
                        self.last_duration_ms = tel.duration_ms;
                    }
                    // Check 15-second pre-preparation lead time for gapless / crossfade!
                    if tel.is_playing
                        && let Some(next_track) = self
                            .queue
                            .take_track_to_prepare(tel.position_ms, self.last_duration_ms)
                    {
                        self.spawn_prepare_next_track(next_track);
                    }
                }
            }
            CoreInternalEvent::HealthTick => {
                self.refresh_provider_health().await;
            }
            CoreInternalEvent::ServerProbeTick => {
                self.spawn_server_health_probes();
            }
            CoreInternalEvent::ServerProbeFinished { provider, snapshot } => {
                match provider {
                    ProviderKind::Yandex => self.health.yandex_server = snapshot,
                    ProviderKind::SoundCloud => self.health.soundcloud_server = snapshot,
                    ProviderKind::Local => {}
                }
                self.publish_health();
            }
            CoreInternalEvent::PlaylistImported {
                result,
                custom_title,
            } => {
                self.finish_playlist_import(result, custom_title).await;
            }
            CoreInternalEvent::PersistSessionTick => {
                if self.state.playback == PlaybackStatus::Playing {
                    self.persist_playback_session().await;
                }
            }
            CoreInternalEvent::ServiceStatus(ev) => {
                tracing::info!(
                    service = %ev.service_name,
                    restarts = ev.restart_count,
                    health = ?ev.health,
                    "supervised service status updated"
                );
                if matches!(ev.health, SubsystemHealth::Degraded(_)) {
                    self.health.audio_engine = ev.health;
                } else if self.audio.is_alive() {
                    self.health.audio_engine = SubsystemHealth::Ready;
                }
                self.publish_health();
            }
            CoreInternalEvent::FeedbackUnauthorized => {
                self.mark_yandex_auth_required();
            }
            CoreInternalEvent::GracefulShutdown => {}
        }
    }

    async fn handle_audio_event(&mut self, event: AudioEvent) {
        match event {
            AudioEvent::TrackLoaded {
                track_uri,
                duration_ms,
                ..
            } => {
                self.queue.record_track_success();
                if duration_ms > 0 {
                    self.last_duration_ms = duration_ms;
                }
                if self.state.playback != PlaybackStatus::Paused {
                    self.state.playback = PlaybackStatus::Playing;
                }

                // Notify Rotor `trackStarted` when playing a wave track
                if self.wave.active
                    && !self.wave.demo_mode
                    && track_uri.provider() == ProviderKind::Yandex
                {
                    let fb = {
                        let mut guard = self.wave_ctrl.lock().await;
                        guard.notify_track_started(track_uri.native_id())
                    };
                    if let Some(desc) = fb {
                        self.wave.last_feedback = Some(desc);
                        self.publish_wave();
                    }
                }

                self.update_media_metadata();
                self.update_media_playback_state();
                self.publish_app();
                self.persist_playback_session().await;
            }
            AudioEvent::BufferingChanged(is_buffering) => {
                if is_buffering && self.state.playback == PlaybackStatus::Playing {
                    self.state.playback = PlaybackStatus::Buffering;
                    self.publish_app();
                } else if !is_buffering && self.state.playback == PlaybackStatus::Buffering {
                    self.state.playback = PlaybackStatus::Playing;
                    self.publish_app();
                }
            }
            AudioEvent::TrackFinished {
                track_uri,
                listened_ms,
                measured_lufs,
                transitioned_to_next,
            } => {
                // Record play history & persist measured SoundCloud LUFS into SQLite
                if let Some(finished_track) = self
                    .queue
                    .current_track()
                    .filter(|t| t.uri == track_uri)
                    .cloned()
                    .or_else(|| self.state.current_track.clone())
                {
                    let _ = self
                        .storage
                        .record_play(finished_track.clone(), listened_ms)
                        .await;
                    if let Some(lufs) = measured_lufs
                        && finished_track.loudness.is_none()
                    {
                        let _ = self
                            .storage
                            .update_track_loudness(
                                track_uri.clone(),
                                Loudness {
                                    integrated_lufs: lufs,
                                    true_peak_db: None,
                                },
                            )
                            .await;
                    }
                }

                // Refresh recent tracks list
                if let Ok(recent) = self.storage.recent_tracks(24).await {
                    self.state.library.recent_tracks = recent;
                }

                // Send Rotor `trackFinished` feedback
                if self.wave.active
                    && !self.wave.demo_mode
                    && track_uri.provider() == ProviderKind::Yandex
                {
                    let fb = {
                        let mut guard = self.wave_ctrl.lock().await;
                        guard.notify_track_finished(
                            track_uri.native_id(),
                            Duration::from_millis(listened_ms),
                        )
                    };
                    if let Some(desc) = fb {
                        self.wave.last_feedback = Some(desc);
                    }
                }

                if let Some(next_uri) = transitioned_to_next {
                    // Seamless gapless/crossfade transition already happened inside `dore-audio`!
                    if let Some(next_track) = self.queue.sync_to_gapless_next(&next_uri).cloned() {
                        self.state.current_track = Some(next_track.clone());
                        self.last_position_ms = 0;
                        self.last_duration_ms = next_track.duration_ms;
                    }
                    self.state.queue = self.queue.snapshot();
                    self.wave.upcoming_count = self.queue.upcoming_count();
                    self.request_wave_refill_if_needed(false);
                    self.update_media_metadata();
                    self.publish_all();
                } else {
                    self.skip_to_next_track(false).await;
                }
            }
            AudioEvent::TrackError { track_uri, error } => {
                let track = self
                    .queue
                    .current_track()
                    .filter(|t| t.uri == track_uri)
                    .cloned()
                    .or_else(|| self.state.current_track.clone());
                if let Some(t) = track {
                    self.handle_track_failure(&t, &error).await;
                }
            }
            AudioEvent::OutputDeviceChanged { device_name } => {
                self.push_toast(
                    ToastKind::Info,
                    format!("Устройство вывода обновлено: {device_name}"),
                );
                self.publish_app();
            }
            AudioEvent::WatchdogTriggered { position_ms, .. } => {
                tracing::warn!(position_ms, "audio watchdog restarted playback pipeline");
                self.push_toast(
                    ToastKind::Info,
                    "Воспроизведение восстановлено после задержки аудиоустройства".to_owned(),
                );
                self.publish_app();
            }
            AudioEvent::CacheUsageChanged { used_bytes } => {
                self.state.settings.cache_used_mb = bytes_to_mb(used_bytes);
                self.publish_app();
            }
        }
    }

    // ========================================================================
    // Helpers
    // ========================================================================

    fn load_current_queue_track(&mut self, start_paused: bool, start_position: Duration) {
        let Some(track) = self.queue.current_track().cloned() else {
            self.audio.stop();
            self.state.current_track = None;
            self.state.playback = PlaybackStatus::Idle;
            self.state.active_codec_label = None;
            self.publish_app();
            return;
        };

        self.play_generation = self.play_generation.saturating_add(1);
        let generation = self.play_generation;

        self.state.current_track = Some(track.clone());
        self.state.playback = if start_paused {
            PlaybackStatus::Paused
        } else {
            PlaybackStatus::Loading
        };
        self.last_position_ms = u64::try_from(start_position.as_millis()).unwrap_or(0);
        self.last_duration_ms = track.duration_ms;
        self.wave.upcoming_count = self.queue.upcoming_count();
        self.publish_all();
        self.publish_progress();
        self.request_wave_refill_if_needed(false);

        let resolver = Arc::clone(&self.resolver);
        let tx = self.internal_tx.clone();
        let storage = self.storage.clone();

        tokio::spawn(async move {
            // Hydrate any locally saved loudness before resolving/playing
            let mut hydrated_track = track;
            if hydrated_track.loudness.is_none()
                && let Ok(Some(cached)) = storage.get_track(hydrated_track.uri.clone()).await
            {
                hydrated_track.loudness = cached.loudness;
            }

            if hydrated_track.uri.provider() == ProviderKind::Local {
                match storage.get_local_track_path(hydrated_track.uri.clone()).await {
                    Ok(Some((file_path, codec_label))) => {
                        let _ = tx.send(CoreInternalEvent::LocalTrackLoaded {
                            generation,
                            track: hydrated_track,
                            file_path,
                            codec_label,
                            start_paused,
                            start_position,
                        });
                    }
                    Ok(None) => {
                        let _ = tx.send(CoreInternalEvent::StreamResolved {
                            generation,
                            track: hydrated_track,
                            start_paused,
                            start_position,
                            result: Err(ProviderError::NotFound),
                        });
                    }
                    Err(err) => {
                        let _ = tx.send(CoreInternalEvent::StreamResolved {
                            generation,
                            track: hydrated_track,
                            start_paused,
                            start_position,
                            result: Err(ProviderError::ApiChanged(err.to_string())),
                        });
                    }
                }
                return;
            }

            // Offline-first: play directly from disk if already downloaded!
            if let Ok(Some(offline_rec)) =
                storage.get_offline_download(hydrated_track.uri.clone()).await
            {
                if offline_rec.file_path.is_file() {
                    let _ = tx.send(CoreInternalEvent::OfflineTrackLoaded {
                        generation,
                        track: hydrated_track,
                        file_path: offline_rec.file_path,
                        codec_label: offline_rec.codec,
                        start_paused,
                        start_position,
                    });
                    return;
                }
                let _ = storage
                    .delete_offline_download(hydrated_track.uri.clone())
                    .await;
            }

            let res = resolver.resolve(&hydrated_track.uri).await;
            let _ = tx.send(CoreInternalEvent::StreamResolved {
                generation,
                track: hydrated_track,
                start_paused,
                start_position,
                result: res,
            });
        });
    }

    fn spawn_prepare_next_track(&self, track: UnifiedTrack) {
        let resolver = Arc::clone(&self.resolver);
        let tx = self.internal_tx.clone();
        let storage = self.storage.clone();

        tokio::spawn(async move {
            let mut hydrated = track;
            if hydrated.loudness.is_none()
                && let Ok(Some(cached)) = storage.get_track(hydrated.uri.clone()).await
            {
                hydrated.loudness = cached.loudness;
            }

            if hydrated.uri.provider() == ProviderKind::Local {
                if let Ok(Some((file_path, _))) =
                    storage.get_local_track_path(hydrated.uri.clone()).await
                {
                    let _ = tx.send(CoreInternalEvent::PreparedLocalTrack {
                        track: hydrated,
                        file_path,
                    });
                }
                return;
            }

            if let Ok(Some(offline_rec)) = storage.get_offline_download(hydrated.uri.clone()).await
                && offline_rec.file_path.is_file()
            {
                let _ = tx.send(CoreInternalEvent::PreparedOfflineTrack {
                    track: hydrated,
                    file_path: offline_rec.file_path,
                });
                return;
            }

            // Architecture section 10.5: if preload fails, retry at lower quality!
            let res = match resolver.resolve(&hydrated.uri).await {
                Ok(stream) => Ok(stream),
                Err(_) => resolver.resolve_lower_quality(&hydrated.uri).await,
            };

            let _ = tx.send(CoreInternalEvent::PreparedStreamResolved {
                track: hydrated,
                result: res,
            });
        });
    }

    async fn skip_to_next_track(&mut self, manual_skip: bool) {
        if manual_skip
            && self.wave.active
            && !self.wave.demo_mode
            && let Some(cur) = self.queue.current_track()
            && cur.provider() == ProviderKind::Yandex
        {
            let fb = {
                let mut guard = self.wave_ctrl.lock().await;
                guard.notify_skip(
                    cur.native_id(),
                    Duration::from_millis(self.last_position_ms),
                )
            };
            if let Some(desc) = fb {
                self.wave.last_feedback = Some(desc);
                self.publish_wave();
            }
        }

        if self.queue.advance_next(manual_skip).is_some() {
            self.state.queue = self.queue.snapshot();
            self.wave.upcoming_count = self.queue.upcoming_count();
            self.load_current_queue_track(false, Duration::ZERO);
        } else if self.wave.active && !self.wave.demo_mode {
            // Queue ran dry in wave mode -> immediately request next batch!
            self.audio.pause();
            self.state.playback = PlaybackStatus::Loading;
            self.publish_app();
            self.request_wave_refill_if_needed(true);
        } else {
            self.audio.pause();
            self.state.playback = PlaybackStatus::Paused;
            self.update_media_playback_state();
            self.publish_app();
        }
    }

    async fn handle_track_failure(&mut self, track: &UnifiedTrack, reason: &str) {
        match self.queue.record_track_failure(reason) {
            FailureDecision::SkipToNext {
                consecutive_failures,
            } => {
                tracing::warn!(
                    track = %track.uri,
                    consecutive_failures,
                    reason,
                    "track failed; skipping to next track"
                );
                self.push_toast(
                    ToastKind::Error,
                    format!("Трек «{}» пропущен: {reason}", track.title),
                );
                if self.queue.advance_next(true).is_some() {
                    self.state.queue = self.queue.snapshot();
                    self.load_current_queue_track(false, Duration::ZERO);
                } else {
                    self.audio.pause();
                    self.state.playback = PlaybackStatus::Error(reason.to_owned());
                    self.publish_app();
                }
            }
            FailureDecision::PauseWithError { message } => {
                tracing::error!(reason, "3 consecutive track failures; pausing playback");
                self.audio.pause();
                self.state.playback = PlaybackStatus::Error(message.clone());
                self.push_toast(ToastKind::Error, message);
                self.update_media_playback_state();
                self.publish_app();
            }
        }
    }

    async fn pause_playback(&mut self) {
        self.audio.pause();
        self.state.playback = PlaybackStatus::Paused;
        self.update_media_playback_state();
        self.publish_app();
        self.persist_playback_session().await;
    }

    fn resume_playback(&mut self) {
        if self.state.current_track.is_some() {
            if self.audio.subscribe_telemetry().borrow().duration_ms == 0
                && self.queue.current_track().is_some()
            {
                // Restored paused track not yet loaded into audio engine -> load & play at saved pos!
                self.load_current_queue_track(false, Duration::from_millis(self.last_position_ms));
                return;
            }
            self.audio.play();
            self.state.playback = PlaybackStatus::Playing;
            self.update_media_playback_state();
            self.publish_app();
        }
    }

    fn start_real_wave(&mut self, seeds: Vec<WaveSeed>, settings: WaveSettings) {
        let Some(wave_provider) = self.yandex_wave.clone() else {
            self.push_toast(
                ToastKind::Error,
                "Войдите в Яндекс Музыку, чтобы запустить «Мою волну»".to_owned(),
            );
            self.publish_app();
            return;
        };

        self.wave.status = LoadStatus::Loading;
        self.wave.seeds = if seeds.is_empty() {
            vec![WaveSeed::OnYourWave]
        } else {
            seeds.clone()
        };
        self.wave.settings = settings.clone();
        self.wave_refill_in_flight = true;
        self.publish_wave();

        let ctrl = Arc::clone(&self.wave_ctrl);
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let mut guard = ctrl.lock().await;
            let res = guard
                .start_wave(wave_provider.as_ref(), seeds.clone(), settings.clone())
                .await
                .map(|tracks| {
                    (
                        tracks,
                        guard.session_id().map(str::to_owned),
                        guard.current_batch_id().map(str::to_owned),
                    )
                });
            let _ = tx.send(CoreInternalEvent::WaveBatchArrived {
                is_start: true,
                seeds,
                settings,
                result: res,
            });
        });
    }

    async fn start_local_demo_wave(&mut self, settings: WaveSettings) {
        let mut tracks = self.state.library.liked_tracks.clone();
        if tracks.is_empty() {
            tracks = self.state.library.recent_tracks.clone();
        }
        if tracks.is_empty() {
            self.push_toast(
                ToastKind::Info,
                "Войдите в Яндекс Музыку для «Моей волны» или добавьте треки SoundCloud в медиатеку"
                    .to_owned(),
            );
            self.publish_app();
            return;
        }

        self.wave.active = true;
        self.wave.demo_mode = true;
        self.wave.status = LoadStatus::Ready;
        self.wave.settings = settings.clone();
        self.wave.vibe_summary = Some(format!(
            "Локальная волна · {}",
            format_wave_vibe_summary(&settings)
        ));
        self.queue.start_wave_queue(tracks);
        self.state.queue = self.queue.snapshot();
        self.wave.upcoming_count = self.queue.upcoming_count();
        self.publish_all();
        self.load_current_queue_track(false, Duration::ZERO);
    }

    async fn stop_wave_internal(&mut self) {
        self.wave.active = false;
        self.wave.demo_mode = false;
        self.wave.status = LoadStatus::Idle;
        self.wave.session_id = None;
        self.queue.stop_wave_mode();
        self.state.queue = self.queue.snapshot();
        {
            let mut guard = self.wave_ctrl.lock().await;
            guard.stop();
        }
        self.publish_all();
    }

    fn request_wave_refill_if_needed(&mut self, force: bool) {
        if !self.wave.active || self.wave.demo_mode || self.wave_refill_in_flight {
            return;
        }
        if !force && !self.queue.needs_wave_refill() {
            return;
        }
        let Some(wave_provider) = self.yandex_wave.clone() else {
            return;
        };

        self.wave_refill_in_flight = true;
        let ctrl = Arc::clone(&self.wave_ctrl);
        let seeds = self.wave.seeds.clone();
        let settings = self.wave.settings.clone();
        let tx = self.internal_tx.clone();

        tokio::spawn(async move {
            let mut guard = ctrl.lock().await;
            let res = guard
                .fetch_next_batch(wave_provider.as_ref())
                .await
                .map(|tracks| {
                    (
                        tracks,
                        guard.session_id().map(str::to_owned),
                        guard.current_batch_id().map(str::to_owned),
                    )
                });
            let _ = tx.send(CoreInternalEvent::WaveBatchArrived {
                is_start: false,
                seeds,
                settings,
                result: res,
            });
        });
    }

    fn handle_search_command(&mut self, query: String, scope: SearchScope) {
        self.search_generation = self.search_generation.saturating_add(1);
        let generation = self.search_generation;
        if let Some(cancel) = self.active_search_cancel.take() {
            cancel.cancel();
        }
        if let Some(prev) = self.active_search_task.take() {
            prev.abort();
        }

        let trimmed = query.trim().to_owned();
        self.state.search.query = query;
        self.state.search.scope = scope;

        if trimmed.is_empty() {
            self.state.search.hits.clear();
            self.state.search.providers.clear();
            self.state.search.status = LoadStatus::Idle;
            self.publish_app();
            return;
        }

        self.state.search.status = LoadStatus::Loading;
        self.publish_app();

        let search = Arc::clone(&self.search);
        let tx = self.internal_tx.clone();
        let cancel = CancellationToken::new();
        self.active_search_cancel = Some(cancel.clone());
        self.active_search_task = Some(tokio::spawn(async move {
            let res = search.search(&trimmed, scope, cancel).await;
            let _ = tx.send(CoreInternalEvent::SearchFinished {
                generation,
                result: res,
            });
        }));
    }

    fn spawn_validate_session(&self, new_token: Option<SecretToken>) {
        let Some(auth_provider) = self.yandex_auth.clone() else {
            return;
        };
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let res = match &new_token {
                Some(tok) => auth_provider.set_token(tok.clone()).await,
                None => auth_provider.validate_token().await,
            };
            let _ = tx.send(CoreInternalEvent::AuthFinished {
                token_to_save: new_token,
                result: res,
            });
        });
    }

    fn trigger_cloud_sync(&mut self) {
        if self.sync_in_flight {
            return;
        }
        self.sync_in_flight = true;
        self.state.library.likes_status = LoadStatus::Loading;
        self.state.library.playlists_status = LoadStatus::Loading;
        self.publish_app();

        let engine = self.sync_engine.clone();
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let evs = engine.sync_all_from_cloud().await;
            let _ = tx.send(CoreInternalEvent::SyncEvents(evs));
        });
    }

    fn trigger_outbox_flush(&self) {
        let engine = self.sync_engine.clone();
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let evs = engine.process_outbox_once().await;
            if !evs.is_empty() {
                let _ = tx.send(CoreInternalEvent::SyncEvents(evs));
            }
        });
    }

    async fn reload_library_from_storage(&mut self) {
        if let Ok(liked) = self.storage.list_liked_tracks().await {
            let uris: HashSet<TrackUri> = liked.iter().map(|t| t.uri.clone()).collect();
            self.state.library.liked_tracks = liked;
            self.state.library.liked_uris = uris;
            self.state.library.likes_status = LoadStatus::Ready;
        }
        if let Ok(playlists) = self.storage.list_playlist_summaries().await {
            self.state.library.playlists = playlists;
            self.state.library.playlists_status = LoadStatus::Ready;
        }
        if let Ok(recent) = self.storage.recent_tracks(24).await {
            self.state.library.recent_tracks = recent;
        }
        if let Ok(local) = self.storage.list_local_tracks().await {
            self.state.library.local_tracks = local;
        }
        if let Ok(offline) = self.storage.list_offline_tracks().await {
            let uris: HashSet<TrackUri> = offline.iter().map(|t| t.uri.clone()).collect();
            self.state.library.offline_tracks = offline;
            self.state.library.offline_uris = uris;
        }
        if let Ok(total_bytes) = self.storage.offline_storage_total_bytes().await {
            self.state.library.offline_total_bytes = total_bytes;
        }
        if let Ok(pending) = self.storage.outbox_pending_count().await {
            self.state.library.sync_pending_count = pending;
        }
        if let Some(active) = &self.state.library.active_playlist
            && let Ok(Some(reloaded)) = self.storage.get_playlist(active.playlist_id.clone()).await
        {
            self.state.library.active_playlist = Some(ActivePlaylistState {
                playlist_id: reloaded.summary.id.clone(),
                status: LoadStatus::Ready,
                playlist: Some(reloaded),
            });
        }
    }

    async fn open_playlist(&mut self, playlist_id: String) {
        match self.storage.get_playlist(playlist_id.clone()).await {
            Ok(Some(pl)) => {
                self.state.library.active_playlist = Some(ActivePlaylistState {
                    playlist_id,
                    status: LoadStatus::Ready,
                    playlist: Some(pl),
                });
            }
            Ok(None) => {
                self.state.library.active_playlist = Some(ActivePlaylistState {
                    playlist_id,
                    status: LoadStatus::Error("Плейлист не найден".to_owned()),
                    playlist: None,
                });
            }
            Err(err) => {
                self.state.library.active_playlist = Some(ActivePlaylistState {
                    playlist_id,
                    status: LoadStatus::Error(err.to_string()),
                    playlist: None,
                });
            }
        }
        self.publish_app();
    }

    fn update_active_playlist_if_matching(&mut self, updated: dore_domain::Playlist) {
        if self
            .state
            .library
            .active_playlist
            .as_ref()
            .is_some_and(|a| a.playlist_id == updated.summary.id)
        {
            self.state.library.active_playlist = Some(ActivePlaylistState {
                playlist_id: updated.summary.id.clone(),
                status: LoadStatus::Ready,
                playlist: Some(updated),
            });
        }
    }

    async fn generate_stress_playlist(&mut self, count: usize) {
        let summary = match self
            .storage
            .create_hybrid_playlist(
                format!("Стресс-тест ({count} треков)"),
                Some("Сгенерирован для проверки виртуализации длинных списков".to_owned()),
            )
            .await
        {
            Ok(s) => s,
            Err(err) => {
                self.push_toast(ToastKind::Error, err.to_string());
                self.publish_app();
                return;
            }
        };

        let mut tracks = Vec::with_capacity(count);
        for idx in 0..count {
            let uri = if idx % 2 == 0 {
                TrackUri::yandex(format!("stress-{idx}"))
            } else {
                TrackUri::soundcloud(format!("stress-{idx}"))
            };
            if let Ok(uri) = uri {
                tracks.push(UnifiedTrack {
                    uri,
                    title: format!("Benchmark Track #{:04}", idx + 1),
                    artists: vec![Artist::named(format!("Artist {}", (idx % 48) + 1))],
                    album: None,
                    duration_ms: 180_000 + ((idx as u64) % 90) * 1_000,
                    artwork_url: None,
                    isrc: None,
                    explicit: false,
                    popularity: Some(100),
                    availability: TrackAvailability::Available,
                    loudness: None,
                });
            }
        }

        if let Ok(pl) = self
            .storage
            .replace_hybrid_playlist_tracks(summary.id.clone(), tracks)
            .await
        {
            self.state.library.active_playlist = Some(ActivePlaylistState {
                playlist_id: pl.summary.id.clone(),
                status: LoadStatus::Ready,
                playlist: Some(pl),
            });
            self.reload_library_from_storage().await;
            self.push_toast(
                ToastKind::Success,
                format!("Создан плейлист на {count} треков"),
            );
            self.publish_app();
        }
    }

    fn spawn_server_health_probes(&mut self) {
        self.health.yandex_server.status = ServerReachability::Checking;
        self.health.soundcloud_server.status = ServerReachability::Checking;
        self.publish_health();

        for (provider, url) in [
            (ProviderKind::Yandex, YANDEX_PROBE_URL),
            (ProviderKind::SoundCloud, SOUNDCLOUD_PROBE_URL),
        ] {
            let net = self.net.clone();
            let tx = self.internal_tx.clone();
            tokio::spawn(async move {
                let checked_at_secs = Some(chrono::Utc::now().timestamp());
                let snapshot = match net.probe_endpoint(url, SERVER_PROBE_TIMEOUT).await {
                    Ok(ms) => ServerStatusSnapshot {
                        status: if ms >= HIGH_LATENCY_THRESHOLD_MS {
                            ServerReachability::HighLatency
                        } else {
                            ServerReachability::Online
                        },
                        latency_ms: Some(ms),
                        error: None,
                        checked_at_secs,
                    },
                    Err(err) => ServerStatusSnapshot {
                        status: ServerReachability::Unreachable,
                        latency_ms: None,
                        error: Some(err.to_string()),
                        checked_at_secs,
                    },
                };
                let _ = tx.send(CoreInternalEvent::ServerProbeFinished { provider, snapshot });
            });
        }
    }

    async fn apply_updated_settings(&mut self, mut next: AppSettings) {
        let prev_proxy = self.state.settings.proxy_url.clone();
        next.cache_used_mb = bytes_to_mb(self.audio.cache_used_bytes());

        self.resolver.set_quality(next.quality);
        self.audio.set_normalization(next.normalization_enabled);
        self.audio.set_crossfade_ms(next.crossfade_ms);
        self.audio
            .set_equalizer(equalizer_settings_to_audio(&next.equalizer));
        self.audio.set_cache_limit_mb(next.cache_limit_mb);
        self.discord_rpc
            .configure(next.discord_rpc_enabled, next.discord_client_id.clone());
        self.sync_discord_rpc();

        // Live proxy reconfiguration if proxy_url changed
        if next.proxy_url != prev_proxy
            && let Some(rebuild) = &self.proxy_rebuild
        {
            let proxy_opt =
                (!next.proxy_url.trim().is_empty()).then(|| next.proxy_url.trim().to_owned());
            let token_opt = self.credentials.load_yandex_token();
            match rebuild(proxy_opt, token_opt) {
                Ok(bundle) => {
                    self.net = bundle.net.clone();
                    self.audio.update_net_client(bundle.net);
                    self.yandex_auth = bundle.yandex_auth;
                    self.yandex_wave = bundle.yandex_wave;
                    self.yandex_playlist_import = bundle.yandex_playlist_import;
                    self.sc_playlist_import = bundle.sc_playlist_import;
                    self.search = bundle.search;
                    self.resolver
                        .replace_providers(bundle.yandex_music.clone(), bundle.soundcloud.clone());
                    self.sync_engine
                        .replace_providers(bundle.yandex_library, bundle.yandex_music);
                    self.push_toast(ToastKind::Success, "Настройки прокси применены".to_owned());
                    self.spawn_server_health_probes();
                }
                Err(err) => {
                    self.push_toast(
                        ToastKind::Error,
                        format!("Некорректный адрес прокси: {err}"),
                    );
                    // Revert proxy_url to last known good value
                    next.proxy_url = prev_proxy;
                }
            }
        }

        self.state.settings = next.clone();
        if let Some(path) = &self.config.settings_path
            && let Err(err) = save_json_atomic(path, &next)
        {
            tracing::warn!(path = %path.display(), error = %err, "failed saving settings.json");
            self.push_toast(
                ToastKind::Error,
                format!("Не удалось сохранить настройки на диск: {err}"),
            );
        }
        self.publish_app();
    }

    async fn refresh_provider_health(&mut self) {
        let ym_cb = self.net.circuit_state(ProviderKind::Yandex);
        let sc_cb = self.net.circuit_state(ProviderKind::SoundCloud);

        let next_ym = if matches!(
            self.state.auth,
            AuthStatus::SignedOut | AuthStatus::Expired { .. }
        ) {
            ProviderHealth::AuthRequired
        } else {
            map_circuit_to_health(ym_cb)
        };

        let next_sc = map_circuit_to_health(sc_cb);
        let offline = matches!(next_ym, ProviderHealth::Degraded(_))
            && matches!(next_sc, ProviderHealth::Degraded(_));

        // Architecture section 2.2: if the audio engine OS thread died, respawn and resume!
        let audio_health = if self.audio.is_alive() {
            SubsystemHealth::Ready
        } else {
            tracing::error!("audio engine thread died unexpectedly; respawning under supervisor");
            self.respawn_audio_engine();
            SubsystemHealth::Degraded("перезапуск аудио-движка".to_owned())
        };

        let changed = self.health.yandex != next_ym
            || self.health.soundcloud != next_sc
            || self.health.audio_engine != audio_health
            || self.health.offline != offline;

        if changed {
            self.health.yandex = next_ym;
            self.health.soundcloud = next_sc;
            self.health.audio_engine = audio_health;
            self.health.offline = offline;
            self.publish_health();
        }
    }

    fn respawn_audio_engine(&mut self) {
        let rt_handle = tokio::runtime::Handle::current();
        let re_resolver: Arc<dyn StreamReResolver> = self.resolver.clone();
        if let Ok((new_audio, new_audio_events)) = AudioEngineHandle::spawn(
            self.config.audio_config.clone(),
            self.net.clone(),
            rt_handle,
            Some(re_resolver),
        ) {
            new_audio.set_volume(self.state.volume);
            new_audio.set_muted(self.state.muted);
            new_audio.set_normalization(self.state.settings.normalization_enabled);
            new_audio.set_crossfade_ms(self.state.settings.crossfade_ms);
            new_audio.set_equalizer(equalizer_settings_to_audio(&self.state.settings.equalizer));
            spawn_audio_bridges(
                &new_audio,
                new_audio_events,
                self.progress_tx.clone(),
                self.spectrum_tx.clone(),
                self.internal_tx.clone(),
            );
            self.audio = new_audio;
            if self.queue.current_track().is_some() {
                let resume_paused = self.state.playback != PlaybackStatus::Playing;
                self.load_current_queue_track(
                    resume_paused,
                    Duration::from_millis(self.last_position_ms),
                );
            }
        }
    }

    async fn persist_playback_session(&self) {
        let session = self.queue.to_persisted_session(
            self.last_position_ms,
            self.state.volume,
            self.state.muted,
        );
        if let Ok(json) = serde_json::to_string(&session) {
            let _ = self
                .storage
                .set_provider_state(SAVED_SESSION_STATE_KEY.to_owned(), json)
                .await;
        }
    }

    async fn restore_saved_playback_session(&mut self) {
        let raw = match self
            .storage
            .get_provider_state(SAVED_SESSION_STATE_KEY.to_owned())
            .await
        {
            Ok(Some(v)) => v,
            _ => return,
        };
        let Ok(session) = serde_json::from_str::<PersistedPlaybackSession>(&raw) else {
            return;
        };

        self.state.volume = session.volume.clamp(0.0, 1.0);
        self.state.muted = session.muted;
        self.state.repeat_mode = session.repeat_mode;
        self.state.shuffle = session.shuffle;
        self.last_position_ms = session.position_ms;

        self.audio.set_volume(self.state.volume);
        self.audio.set_muted(self.state.muted);

        self.queue.restore_from_session(session);
        self.state.queue = self.queue.snapshot();
        if let Some(cur) = self.queue.current_track().cloned() {
            self.last_duration_ms = cur.duration_ms;
            self.state.current_track = Some(cur);
            // Restore paused so launching the app never blasts unexpected sound
            self.state.playback = PlaybackStatus::Paused;
            self.publish_progress();
            self.update_media_metadata();
            self.update_media_playback_state();
        }
    }

    async fn persist_sc_client_id_if_changed(&mut self) {
        let Some(getter) = &self.sc_client_id_getter else {
            return;
        };
        if let Some(cid) = (getter)().await
            && self.last_persisted_sc_client_id.as_deref() != Some(cid.as_str())
            && self
                .storage
                .set_provider_state("sc_client_id".to_owned(), cid.clone())
                .await
                .is_ok()
        {
            self.last_persisted_sc_client_id = Some(cid);
        }
    }

    fn mark_yandex_auth_required(&mut self) {
        let prev = self.state.auth.account().cloned();
        self.state.auth = AuthStatus::Expired { previous: prev };
        self.health.yandex = ProviderHealth::AuthRequired;
        self.publish_all();
    }

    fn update_media_metadata(&self) {
        if let Some(track) = &self.state.current_track {
            self.media_controls.set_metadata(&MediaTrackMetadata {
                title: track.title.clone(),
                artist: track.artists_display(),
                album: track.album.as_ref().map(|a| a.title.clone()),
                cover_url: track.artwork_url.clone(),
                duration: (self.last_duration_ms > 0)
                    .then(|| Duration::from_millis(self.last_duration_ms)),
            });
        }
    }

    fn update_media_playback_state(&self) {
        let pos = Duration::from_millis(self.last_position_ms);
        let state = match self.state.playback {
            PlaybackStatus::Playing | PlaybackStatus::Buffering => MediaPlaybackState::Playing(pos),
            PlaybackStatus::Paused | PlaybackStatus::Loading => MediaPlaybackState::Paused(pos),
            PlaybackStatus::Idle | PlaybackStatus::Error(_) => MediaPlaybackState::Stopped,
        };
        self.media_controls.set_playback(state);
        self.sync_discord_rpc();
    }

    fn sync_discord_rpc(&self) {
        if self.state.playback == PlaybackStatus::Playing
            && let Some(track) = &self.state.current_track
        {
            let now_secs = chrono::Utc::now().timestamp();
            let pos_secs = i64::try_from(self.last_position_ms / 1000).unwrap_or(0);
            let dur_ms = self.last_duration_ms.max(track.duration_ms);
            let dur_secs = i64::try_from(dur_ms / 1000).unwrap_or(0);
            let (start_unix_secs, end_unix_secs) = if dur_secs > 0 {
                let start = now_secs.saturating_sub(pos_secs);
                let remaining = dur_secs.saturating_sub(pos_secs).max(0);
                (Some(start), Some(now_secs.saturating_add(remaining)))
            } else {
                (Some(now_secs), None)
            };

            self.discord_rpc.set_activity(DiscordActivity {
                title: track.title.clone(),
                artist: track.artists_display(),
                album: track.album.as_ref().map(|a| a.title.clone()),
                artwork_url: track.artwork_url.clone(),
                start_unix_secs,
                end_unix_secs,
            });
        } else {
            self.discord_rpc.clear();
        }
    }

    fn push_toast(&mut self, kind: ToastKind, message: String) {
        let id = self.next_toast_id;
        self.next_toast_id = self.next_toast_id.saturating_add(1);
        self.state.toasts.push(ToastMessage { id, kind, message });
        if self.state.toasts.len() > 4 {
            let overflow = self.state.toasts.len() - 4;
            self.state.toasts.drain(..overflow);
        }
    }

    fn publish_app(&self) {
        let _ = self.app_tx.send(self.state.clone());
    }

    fn publish_wave(&self) {
        let _ = self.wave_tx.send(self.wave.clone());
    }

    fn publish_health(&self) {
        let _ = self.health_tx.send(self.health.clone());
    }

    fn publish_progress(&self) {
        let _ = self.progress_tx.send(PlaybackProgress {
            position_ms: self.last_position_ms,
            duration_ms: self.last_duration_ms,
            buffered_ratio: 0.0,
            is_playing: self.state.playback == PlaybackStatus::Playing,
        });
    }

    fn publish_all(&self) {
        self.publish_app();
        self.publish_wave();
        self.publish_health();
    }
}

fn spawn_audio_bridges(
    audio: &AudioEngineHandle,
    mut audio_events: mpsc::UnboundedReceiver<AudioEvent>,
    progress_tx: watch::Sender<PlaybackProgress>,
    spectrum_tx: watch::Sender<SpectrumBins>,
    internal_tx: mpsc::UnboundedSender<CoreInternalEvent>,
) {
    let ev_tx = internal_tx.clone();
    tokio::spawn(async move {
        while let Some(ev) = audio_events.recv().await {
            if ev_tx.send(CoreInternalEvent::Audio(ev)).is_err() {
                break;
            }
        }
    });

    let mut tel_rx = audio.subscribe_telemetry();
    tokio::spawn(async move {
        while tel_rx.changed().await.is_ok() {
            let tel = *tel_rx.borrow_and_update();
            if tel.duration_ms > 0 || tel.is_playing || tel.is_buffering {
                let _ = progress_tx.send(PlaybackProgress {
                    position_ms: tel.position_ms,
                    duration_ms: tel.duration_ms,
                    buffered_ratio: tel.buffered_ratio,
                    is_playing: tel.is_playing,
                });
            }
            if internal_tx
                .send(CoreInternalEvent::TelemetryTick(tel))
                .is_err()
            {
                break;
            }
        }
    });

    let mut spec_rx = audio.subscribe_spectrum();
    tokio::spawn(async move {
        while spec_rx.changed().await.is_ok() {
            let snap: SpectrumSnapshot = *spec_rx.borrow_and_update();
            let mut bins = [0.0f32; SPECTRUM_BAND_COUNT];
            let copy_len = bins.len().min(snap.bins.len());
            if let (Some(dst), Some(src)) = (bins.get_mut(..copy_len), snap.bins.get(..copy_len)) {
                dst.copy_from_slice(src);
            }
            let _ = spectrum_tx.send(SpectrumBins {
                bins,
                bass_energy: snap.bass_energy,
                is_active: snap.is_active,
            });
        }
    });
}

fn map_circuit_to_health(snapshot: CircuitStateSnapshot) -> ProviderHealth {
    match snapshot {
        CircuitStateSnapshot::Closed { .. } | CircuitStateSnapshot::HalfOpen => {
            ProviderHealth::Healthy
        }
        CircuitStateSnapshot::Open { remaining } => ProviderHealth::Degraded(format!(
            "предохранитель открыт (повтор через {} с)",
            remaining.as_secs().max(1)
        )),
    }
}

fn equalizer_settings_to_audio(
    eq: &crate::contract::EqualizerSettings,
) -> dore_audio::EqualizerParams {
    dore_audio::EqualizerParams {
        enabled: eq.enabled,
        preamp_db: eq.preamp_db,
        band_gains_db: eq.bands_db,
    }
}

fn bytes_to_mb(bytes: u64) -> u32 {
    let mb = bytes / (1024 * 1024);
    u32::try_from(mb).unwrap_or(u32::MAX)
}

impl DoreCoreActor {
    fn start_playlist_import(&mut self, url: String, custom_title: Option<String>) {
        let trimmed = url.trim().to_owned();
        let Some(provider) = crate::contract::detect_playlist_url_provider(&trimmed) else {
            let msg = "Поддерживаются ссылки на плейлисты Яндекс Музыки и SoundCloud".to_owned();
            self.state.library.playlist_import_status = LoadStatus::Error(msg.clone());
            self.push_toast(ToastKind::Error, msg);
            self.publish_app();
            return;
        };

        let importer = match provider {
            ProviderKind::Yandex => self.yandex_playlist_import.clone(),
            ProviderKind::SoundCloud => self.sc_playlist_import.clone(),
            ProviderKind::Local => None,
        };
        let Some(importer) = importer else {
            let msg = "Импорт плейлистов для этого провайдера не настроен".to_owned();
            self.state.library.playlist_import_status = LoadStatus::Error(msg.clone());
            self.push_toast(ToastKind::Error, msg);
            self.publish_app();
            return;
        };

        self.state.library.playlist_import_status = LoadStatus::Loading;
        self.publish_app();

        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let res = importer
                .fetch_playlist_by_url(&trimmed)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(CoreInternalEvent::PlaylistImported {
                result: res,
                custom_title,
            });
        });
    }

    async fn finish_playlist_import(
        &mut self,
        result: Result<dore_domain::ImportedPlaylist, String>,
        custom_title: Option<String>,
    ) {
        let imported = match result {
            Ok(p) => p,
            Err(err) => {
                self.state.library.playlist_import_status = LoadStatus::Error(err.clone());
                self.push_toast(ToastKind::Error, format!("Ошибка импорта: {err}"));
                self.publish_app();
                return;
            }
        };

        if imported.tracks.is_empty() {
            let msg = "Плейлист пуст или недоступен".to_owned();
            self.state.library.playlist_import_status = LoadStatus::Error(msg.clone());
            self.push_toast(ToastKind::Error, msg);
            self.publish_app();
            return;
        }

        let title = custom_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if imported.title.trim().is_empty() {
                    "Импортированный плейлист".to_owned()
                } else {
                    imported.title.clone()
                }
            });

        let summary = match self
            .storage
            .create_hybrid_playlist(title.clone(), imported.description.clone())
            .await
        {
            Ok(s) => s,
            Err(err) => {
                let msg = err.to_string();
                self.state.library.playlist_import_status = LoadStatus::Error(msg.clone());
                self.push_toast(ToastKind::Error, msg);
                self.publish_app();
                return;
            }
        };

        if let Err(err) = self
            .storage
            .replace_hybrid_playlist_tracks(summary.id.clone(), imported.tracks.clone())
            .await
        {
            let msg = err.to_string();
            self.state.library.playlist_import_status = LoadStatus::Error(msg.clone());
            self.push_toast(ToastKind::Error, msg);
            self.publish_app();
            return;
        }

        if let Some(cover) = imported.cover_url {
            let _ = self
                .storage
                .update_playlist_cover(summary.id.clone(), Some(cover))
                .await;
        }

        self.reload_library_from_storage().await;
        self.open_playlist(summary.id.clone()).await;
        self.state.library.playlist_import_status = LoadStatus::Ready;
        self.push_toast(
            ToastKind::Success,
            format!(
                "Импортирован плейлист «{}» ({} треков)",
                title,
                imported.tracks.len()
            ),
        );
        self.publish_app();
    }

    fn spawn_import_local_files(&self, paths: Vec<PathBuf>) {
        let storage = self.storage.clone();
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            let expanded = tokio::task::spawn_blocking(move || collect_audio_files(&paths))
                .await
                .unwrap_or_default();

            let mut added = 0usize;
            let mut skipped = 0usize;
            let mut first_error: Option<String> = None;

            for file_path in expanded {
                let probe_path = file_path.clone();
                let meta_res = tokio::task::spawn_blocking(move || {
                    dore_audio::probe_local_audio_file(&probe_path)
                })
                .await;

                let meta = match meta_res {
                    Ok(Ok(m)) => m,
                    Ok(Err(err)) => {
                        skipped = skipped.saturating_add(1);
                        if first_error.is_none() {
                            first_error = Some(err.to_string());
                        }
                        continue;
                    }
                    Err(err) => {
                        skipped = skipped.saturating_add(1);
                        if first_error.is_none() {
                            first_error = Some(err.to_string());
                        }
                        continue;
                    }
                };

                let canonical = std::fs::canonicalize(&file_path).unwrap_or(file_path);
                let id_hash = hash_local_path(&canonical);
                let Ok(uri) = TrackUri::local(id_hash) else {
                    skipped = skipped.saturating_add(1);
                    continue;
                };

                let track = UnifiedTrack {
                    uri,
                    title: meta.title,
                    artists: vec![dore_domain::Artist::named(meta.artist)],
                    album: meta.album.map(|t| dore_domain::Album {
                        id: None,
                        title: t,
                        year: None,
                        artwork_url: None,
                    }),
                    duration_ms: meta.duration_ms,
                    artwork_url: None,
                    isrc: None,
                    explicit: false,
                    popularity: None,
                    availability: dore_domain::TrackAvailability::Available,
                    loudness: None,
                };

                let record = dore_storage::LocalTrackRecord {
                    track,
                    file_path: canonical,
                    file_size_bytes: meta.file_size_bytes,
                    codec_label: meta.codec_label,
                };

                if let Err(err) = storage.upsert_local_track(record).await {
                    skipped = skipped.saturating_add(1);
                    if first_error.is_none() {
                        first_error = Some(err.to_string());
                    }
                } else {
                    added = added.saturating_add(1);
                }
            }

            let _ = tx.send(CoreInternalEvent::LocalFilesImported {
                added,
                skipped,
                first_error,
            });
        });
    }

    fn enqueue_offline_download(&mut self, track: UnifiedTrack, quiet: bool) {
        if track.provider() == ProviderKind::Local {
            if !quiet {
                self.push_toast(
                    ToastKind::Info,
                    "Локальный трек уже находится на диске".to_owned(),
                );
                self.publish_app();
            }
            return;
        }
        if !track.availability.is_full_track() {
            if !quiet {
                self.push_toast(
                    ToastKind::Error,
                    "Этот трек недоступен для офлайн-скачивания".to_owned(),
                );
                self.publish_app();
            }
            return;
        }
        if self.state.library.offline_uris.contains(&track.uri)
            || self.state.library.downloading_uris.contains_key(&track.uri)
        {
            return;
        }
        let Some(offline_dir) = self.config.offline_dir.clone() else {
            self.push_toast(
                ToastKind::Error,
                "Папка офлайн-загрузок не настроена".to_owned(),
            );
            self.publish_app();
            return;
        };

        self.state
            .library
            .downloading_uris
            .insert(track.uri.clone(), 0);
        self.publish_app();

        let resolver = Arc::clone(&self.resolver);
        let net = self.net.clone();
        let semaphore = Arc::clone(&self.download_semaphore);
        let tx = self.internal_tx.clone();
        let quality = self.state.settings.quality;

        tokio::spawn(async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return;
            };

            let resolved = match resolver.resolve(&track.uri).await {
                Ok(r) => r,
                Err(err) => {
                    let _ = tx.send(CoreInternalEvent::OfflineDownloadFinished {
                        track,
                        quiet,
                        result: Err(err.to_string()),
                    });
                    return;
                }
            };

            let container = match &resolved.source {
                dore_domain::StreamSource::Progressive { container, .. } => *container,
                dore_domain::StreamSource::Hls { container, .. } => *container,
            };
            let ext = dore_audio::offline_file_extension(container);
            let filename = format!(
                "{}_{}.{}",
                track.provider().as_str(),
                hash_offline_id(track.native_id()),
                ext
            );
            let target_path = offline_dir.join(filename);
            let uri_for_prog = track.uri.clone();
            let tx_prog = tx.clone();

            let dl_res = dore_audio::download_resolved_stream_to_file(
                &net,
                track.provider(),
                &resolved,
                &target_path,
                move |pct| {
                    let _ = tx_prog.send(CoreInternalEvent::OfflineDownloadProgress {
                        uri: uri_for_prog.clone(),
                        pct,
                    });
                },
            )
            .await;

            let mapped = dl_res.map(|ok| dore_storage::OfflineDownloadRecord {
                track_uri: track.uri.clone(),
                file_path: ok.file_path,
                file_size_bytes: ok.bytes_written,
                codec: format!("{:?}", ok.codec).to_ascii_uppercase(),
                container: dore_audio::offline_file_extension(ok.container).to_owned(),
                bitrate_kbps: ok.bitrate_kbps,
                quality: format!("{quality:?}").to_ascii_lowercase(),
                downloaded_at: chrono::Utc::now(),
            });

            let _ = tx.send(CoreInternalEvent::OfflineDownloadFinished {
                track,
                quiet,
                result: mapped,
            });
        });
    }

    async fn download_playlist_offline(&mut self, playlist_id: String) {
        let Ok(Some(pl)) = self.storage.get_playlist(playlist_id).await else {
            self.push_toast(ToastKind::Error, "Плейлист не найден".to_owned());
            self.publish_app();
            return;
        };

        let tracks: Vec<UnifiedTrack> = pl
            .items
            .into_iter()
            .map(|i| i.track)
            .filter(|t| {
                t.provider() != ProviderKind::Local
                    && t.availability.is_full_track()
                    && !self.state.library.offline_uris.contains(&t.uri)
                    && !self.state.library.downloading_uris.contains_key(&t.uri)
            })
            .collect();

        let count = tracks.len();
        if count == 0 {
            self.push_toast(
                ToastKind::Info,
                "Все доступные треки плейлиста уже скачаны".to_owned(),
            );
            self.publish_app();
            return;
        }

        for t in tracks {
            self.enqueue_offline_download(t, true);
        }
        self.push_toast(
            ToastKind::Info,
            format!("Начата офлайн-загрузка плейлиста ({count} треков)"),
        );
        self.publish_app();
    }
}

fn collect_audio_files(inputs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for p in inputs {
        collect_recursive(p, 0, &mut seen, &mut out);
    }
    out
}

fn collect_recursive(
    path: &std::path::Path,
    depth: usize,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    if depth > 4 {
        return;
    }
    if path.is_file() {
        if dore_audio::is_supported_local_audio_path(path) {
            let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            if seen.insert(key.clone()) {
                out.push(key);
            }
        }
        return;
    }
    if path.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        for entry in entries.flatten() {
            collect_recursive(&entry.path(), depth.saturating_add(1), seen, out);
        }
    }
}

fn hash_local_path(path: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(path.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let full = hex::encode(digest);
    full.chars().take(24).collect()
}

fn hash_offline_id(native_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(native_id.as_bytes());
    let digest = hasher.finalize();
    let full = hex::encode(digest);
    full.chars().take(24).collect()
}
