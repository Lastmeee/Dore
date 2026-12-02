//! Stable UI ↔ Core contract (`UiCommand`, state snapshots, telemetry signals, and `CoreHandle`).
//!
//! Block B (`dore-desktop`) talks exclusively through [`CoreHandle`] so that Block C (`dore-core`
//! real runtime) replaces [`crate::MockCore`] with zero screen rewrites.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use dore_domain::{
    AccountInfo, Playlist, PlaylistSummary, ProviderKind, QualityPreference, SecretToken, TrackUri,
    UnifiedTrack, WaveSeed, WaveSettings,
};
use dore_search::{ProviderSearchReport, SearchHit, SearchScope};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// Number of FFT frequency bands published to the UI `<canvas>` visualizer.
pub const SPECTRUM_BAND_COUNT: usize = 32;

/// Error returned when sending a [`UiCommand`] to a [`CoreHandle`] fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreCommandError {
    /// Core runtime channel has been closed / shut down.
    #[error("ядро приложения остановлено")]
    ChannelClosed,
}

/// Fault-injection modes supported by [`crate::MockCore`] for testing error banners,
/// empty/offline screens, and re-authentication prompts without breaking real network config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultSimulation {
    /// Normal operation against real Block A providers.
    #[default]
    None,
    /// Simulate total loss of network connectivity.
    Offline,
    /// Simulate Yandex Music `401 Unauthorized` (session expired / login required).
    YandexAuthRequired,
    /// Simulate SoundCloud circuit-breaker open / degraded API.
    SoundCloudDegraded,
    /// Simulate Yandex Music temporary API degradation.
    YandexDegraded,
}

impl FaultSimulation {
    /// Human-readable Russian label for diagnostic controls.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "Нормальный режим",
            Self::Offline => "Нет сети (Offline)",
            Self::YandexAuthRequired => "Яндекс: требуется вход (401)",
            Self::SoundCloudDegraded => "SoundCloud: деградация",
            Self::YandexDegraded => "Яндекс: деградация",
        }
    }
}

/// All commands that the Dioxus UI can dispatch to the core runtime.
#[derive(Debug, Clone)]
pub enum UiCommand {
    // --- Playback & Queue ---
    /// Plays a specific track and optionally replaces the active queue context.
    PlayTrack {
        /// Track to play immediately.
        track: UnifiedTrack,
        /// Optional surrounding track list (e.g. search results, likes, playlist).
        context_queue: Vec<UnifiedTrack>,
        /// Index of `track` inside `context_queue` when provided.
        start_index: Option<usize>,
    },
    /// Jumps playback to an existing index in the current queue.
    PlayQueueIndex(usize),
    /// Toggles between playing and paused states.
    TogglePlayPause,
    /// Explicitly pauses playback.
    Pause,
    /// Explicitly resumes playback.
    Resume,
    /// Advances to the next track in the queue (or My Wave batch).
    NextTrack,
    /// Returns to the start of the current track or jumps to the previous track.
    PreviousTrack,
    /// Seeks the active track to `position`.
    Seek(Duration),
    /// Sets normalized output volume (`0.0..=1.0`).
    SetVolume(f32),
    /// Toggles audio mute without forgetting the previous volume.
    ToggleMute,
    /// Cycles or sets repeat mode.
    SetRepeatMode(RepeatMode),
    /// Toggles queue shuffle.
    ToggleShuffle,
    /// Inserts a track immediately after the currently playing queue item.
    AddToQueueNext(UnifiedTrack),
    /// Appends a track to the end of the active queue.
    AddToQueueEnd(UnifiedTrack),
    /// Removes a track at `index` from the queue.
    RemoveFromQueue(usize),
    /// Moves a queued track from `from` to `to`.
    ReorderQueue {
        /// Source zero-based index.
        from: usize,
        /// Destination zero-based index.
        to: usize,
    },
    /// Clears all upcoming tracks (or the entire queue).
    ClearQueue,

    // --- My Wave ("Моя волна") ---
    /// Starts (or restarts) a Rotor "Моя волна" session with the given seeds and tuning.
    StartWave {
        /// Station/mood/genre seeds (defaults to `[WaveSeed::OnYourWave]` when empty).
        seeds: Vec<WaveSeed>,
        /// Wave character/mood/language preferences.
        settings: WaveSettings,
    },
    /// Starts a simulated demo wave when the user has not signed in to Yandex yet.
    StartDemoWave {
        /// Wave character/mood/language preferences.
        settings: WaveSettings,
    },
    /// Stops wave mode and returns the queue to standard mode.
    StopWave,
    /// Updates wave tuning settings (restarts the active wave when running).
    UpdateWaveSettings(WaveSettings),
    /// Sends a `dislike` signal for the active wave track and skips to the next one.
    WaveDislikeCurrent,
    /// Requests the next batch of wave tracks immediately.
    WaveLoadMore,

    // --- Unified Search ---
    /// Executes parallel cross-provider search (superseding any previous in-flight search).
    Search {
        /// User query text.
        query: String,
        /// Provider scope tab (`All`, `Only(Yandex)`, `Only(SoundCloud)`).
        scope: SearchScope,
    },
    /// Cancels any currently running search request.
    CancelSearch,
    /// Clears query and search results.
    ClearSearch,

    // --- Authentication ---
    /// Validates and stores a Yandex OAuth token (from in-app WebView OAuth or manual input).
    LoginWithToken(SecretToken),
    /// Re-validates the currently stored Yandex token.
    ValidateSession,
    /// Logs out of Yandex Music and clears the stored token.
    Logout,

    // --- Library & Hybrid/Cloud Playlists ---
    /// Refreshes liked tracks and user playlists from Yandex Cloud (and merges local items).
    RefreshLibrary,
    /// Optimistically toggles ❤️ like status for a track (syncs to Yandex Cloud for YM tracks).
    ToggleLike(UnifiedTrack),
    /// Loads/opens a playlist by local ID (`"yandex:<kind>"` or hybrid UUID).
    OpenPlaylist(String),
    /// Creates a new local hybrid Dore playlist.
    CreateHybridPlaylist {
        /// Playlist title.
        title: String,
        /// Optional description.
        description: Option<String>,
    },
    /// Copies a cloud Yandex playlist into a local editable hybrid Dore playlist.
    CloneCloudToHybrid {
        /// Source playlist ID.
        playlist_id: String,
    },
    /// Deletes a local hybrid Dore playlist.
    DeleteHybridPlaylist {
        /// Target hybrid playlist ID.
        playlist_id: String,
    },
    /// Appends a track to a playlist (local hybrid immediately, or Yandex Cloud via `change-relative`).
    AddTrackToPlaylist {
        /// Target playlist ID.
        playlist_id: String,
        /// Track to append.
        track: UnifiedTrack,
    },
    /// Removes a track at `index` from a playlist.
    RemoveTrackFromPlaylist {
        /// Target playlist ID.
        playlist_id: String,
        /// Zero-based index inside the playlist.
        index: usize,
    },
    /// Reorders a track inside a hybrid playlist from `from` to `to`.
    ReorderPlaylistTrack {
        /// Target playlist ID.
        playlist_id: String,
        /// Source index.
        from: usize,
        /// Destination index.
        to: usize,
    },
    /// Generates a synthetic benchmark playlist with `count` tracks (for verifying 1000+ row virtualization).
    GenerateStressPlaylist {
        /// Number of tracks to generate (clamped to `100..=5000`).
        count: usize,
    },
    /// Imports a public or shared playlist by URL from Yandex Music or SoundCloud into a new hybrid playlist.
    ImportPlaylistByUrl {
        /// Playlist URL pasted by the user.
        url: String,
        /// Optional custom title overriding the remote playlist title.
        custom_title: Option<String>,
    },
    /// Imports local audio files or directories into the library.
    ImportLocalFiles {
        /// File or directory paths selected by the user.
        paths: Vec<std::path::PathBuf>,
    },
    /// Removes a local audio track from the Dore library (does not delete the file on disk).
    RemoveLocalTrack(TrackUri),
    /// Downloads a single track for offline playback.
    DownloadTrackOffline(UnifiedTrack),
    /// Queues all available non-downloaded tracks in a playlist for offline playback.
    DownloadPlaylistOffline(String),
    /// Deletes a single offline-downloaded track from disk and database.
    RemoveOfflineTrack(TrackUri),
    /// Deletes all offline-downloaded tracks from disk and database.
    ClearAllOfflineDownloads,

    // --- Settings, Lifecycle & Diagnostics ---
    /// Persists updated user settings.
    UpdateSettings(AppSettings),
    /// Clears simulated/disk audio cache and resets cache statistics.
    ClearAudioCache,
    /// Informs the core whether the desktop window is visible (pauses 60 Hz spectrum when hidden).
    SetWindowVisible(bool),
    /// Dismisses a transient toast notification by ID.
    DismissToast(u64),
    /// Retries a degraded/errored provider (re-checks health & refreshes relevant data).
    RetryProvider(ProviderKind),
    /// Acknowledges and hides the previous-run crash report banner.
    DismissCrashReport,
    /// Exits Safe Mode for the current session (re-enabling cloud auto-sync).
    ExitSafeMode,
    /// Triggers an immediate server reachability & RTT latency probe for Yandex & SoundCloud.
    CheckServerHealth,
    /// Changes mock fault-injection mode (no-op in production core).
    SetFaultSimulation(FaultSimulation),
}

/// Yandex authentication lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AuthStatus {
    /// Checking saved credentials on startup.
    Checking,
    /// User has not signed in to Yandex Music (SoundCloud & hybrid playlists still work).
    #[default]
    SignedOut,
    /// Authenticated with a validated Yandex Music token.
    Authenticated(AccountInfo),
    /// Previously signed-in session expired (`401`) and requires re-login.
    Expired {
        /// Last known account info before expiration, if any.
        previous: Option<AccountInfo>,
    },
}

impl AuthStatus {
    /// Returns the authenticated [`AccountInfo`] when currently signed in.
    #[must_use]
    pub const fn account(&self) -> Option<&AccountInfo> {
        match self {
            Self::Authenticated(info) => Some(info),
            Self::Checking | Self::SignedOut | Self::Expired { .. } => None,
        }
    }

    /// Returns `true` when Yandex Music is actively signed in.
    #[must_use]
    pub const fn is_authenticated(&self) -> bool {
        matches!(self, Self::Authenticated(_))
    }
}

/// High-level playback transport state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PlaybackStatus {
    /// No track loaded.
    #[default]
    Idle,
    /// Resolving stream / preparing decoder.
    Loading,
    /// Waiting for stream chunks (audio underrun).
    Buffering,
    /// Actively playing audio (or simulated clock in `MockCore`).
    Playing,
    /// Playback paused at current position.
    Paused,
    /// Playback halted after error (e.g. 3 consecutive track failures).
    Error(String),
}

/// Queue repeat mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepeatMode {
    /// Play through the queue once.
    #[default]
    Off,
    /// Repeat the entire queue.
    All,
    /// Repeat the current track.
    One,
}

impl RepeatMode {
    /// Cycles `Off -> All -> One -> Off`.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }
}

/// Active queue operating mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueMode {
    /// Normal user queue (from search, likes, or playlists).
    #[default]
    Standard,
    /// Endless personalized "Моя волна" queue managed by Rotor.
    MyWave,
}

/// Snapshot of the active playback queue.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QueueState {
    /// Tracks currently in the queue.
    pub items: Vec<UnifiedTrack>,
    /// Index of the currently active track inside `items`.
    pub current_index: Option<usize>,
    /// Whether the queue is standard or driven by "Моя волна".
    pub mode: QueueMode,
}

/// Generic asynchronous screen/section load status.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LoadStatus {
    /// Not yet loaded / idle.
    #[default]
    Idle,
    /// In-flight network or storage operation.
    Loading,
    /// Data loaded cleanly.
    Ready,
    /// Provider requires user authentication before loading this section.
    AuthRequired,
    /// Load failed with a user-facing message.
    Error(String),
}

/// Unified search UI state snapshot.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SearchState {
    /// Current query string.
    pub query: String,
    /// Selected provider filter (`All`, `Only(Yandex)`, `Only(SoundCloud)`).
    pub scope: SearchScope,
    /// Search request status.
    pub status: LoadStatus,
    /// Deduplicated, scored search hits.
    pub hits: Vec<SearchHit>,
    /// Per-provider search health/timing diagnostics.
    pub providers: Vec<ProviderSearchReport>,
}

/// Loaded playlist view state.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivePlaylistState {
    /// Playlist ID being viewed.
    pub playlist_id: String,
    /// Load status.
    pub status: LoadStatus,
    /// Loaded playlist metadata + ordered tracks.
    pub playlist: Option<Playlist>,
}

/// Unified library snapshot (liked tracks, cloud/hybrid playlists, recent history).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LibraryState {
    /// Status of loading liked tracks.
    pub likes_status: LoadStatus,
    /// Unified liked tracks (Yandex Cloud + local SoundCloud likes).
    pub liked_tracks: Vec<UnifiedTrack>,
    /// Fast lookup set of liked track URIs for O(1) heart rendering.
    pub liked_uris: HashSet<TrackUri>,
    /// Status of loading playlist list.
    pub playlists_status: LoadStatus,
    /// Combined list of hybrid Dore playlists and Yandex Cloud playlists.
    pub playlists: Vec<PlaylistSummary>,
    /// Currently opened playlist detail view, if any.
    pub active_playlist: Option<ActivePlaylistState>,
    /// Recently played tracks (most recent first).
    pub recent_tracks: Vec<UnifiedTrack>,
    /// Imported local audio tracks on disk.
    pub local_tracks: Vec<UnifiedTrack>,
    /// Tracks downloaded for offline playback (most recently downloaded first).
    pub offline_tracks: Vec<UnifiedTrack>,
    /// Fast lookup set of offline-downloaded track URIs.
    pub offline_uris: HashSet<TrackUri>,
    /// Active offline download progress (`0..=100`%) keyed by track URI.
    pub downloading_uris: HashMap<TrackUri, u8>,
    /// Total bytes used by all offline-downloaded tracks on disk.
    pub offline_total_bytes: u64,
    /// Number of unsent local mutations queued in outbox.
    pub sync_pending_count: usize,
    /// Status of importing a playlist by URL.
    pub playlist_import_status: LoadStatus,
}

/// Detects whether `raw_url` points to a Yandex Music or SoundCloud playlist URL.
#[must_use]
pub fn detect_playlist_url_provider(raw_url: &str) -> Option<ProviderKind> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = url::Url::parse(&with_scheme).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host.starts_with("music.yandex.") || host.starts_with("www.music.yandex.") {
        Some(ProviderKind::Yandex)
    } else if matches!(
        host.as_str(),
        "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com" | "on.soundcloud.com"
    ) {
        Some(ProviderKind::SoundCloud)
    } else {
        None
    }
}

/// User-configurable keyboard shortcuts stored as layout-independent `KeyboardEvent.code` combos
/// (e.g. `"Space"`, `"Ctrl+ArrowRight"`, `"KeyM"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeySettings {
    pub play_pause: String,
    pub next_track: String,
    pub prev_track: String,
    pub seek_forward: String,
    pub seek_backward: String,
    pub volume_up: String,
    pub volume_down: String,
    pub toggle_mute: String,
}

impl Default for HotkeySettings {
    fn default() -> Self {
        Self {
            play_pause: "Space".to_owned(),
            next_track: "Ctrl+ArrowRight".to_owned(),
            prev_track: "Ctrl+ArrowLeft".to_owned(),
            seek_forward: "ArrowRight".to_owned(),
            seek_backward: "ArrowLeft".to_owned(),
            volume_up: "ArrowUp".to_owned(),
            volume_down: "ArrowDown".to_owned(),
            toggle_mute: "KeyM".to_owned(),
        }
    }
}

/// Number of graphic equalizer bands.
pub const EQ_BAND_COUNT: usize = 10;

/// Display labels for the 10 graphic equalizer frequency bands.
pub const EQ_BAND_LABELS: [&str; EQ_BAND_COUNT] = [
    "32", "64", "125", "250", "500", "1k", "2k", "4k", "8k", "16k",
];

/// Built-in graphic equalizer preset definition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EqualizerPreset {
    /// Stable identifier persisted in settings (`"flat"`, `"rock"`, etc.).
    pub id: &'static str,
    /// Localized display label.
    pub label: &'static str,
    /// Preamp gain in dB.
    pub preamp_db: f32,
    /// Per-band gain values in dB (`-12.0..=+12.0`).
    pub bands_db: [f32; EQ_BAND_COUNT],
}

/// Built-in equalizer presets.
pub const EQUALIZER_PRESETS: &[EqualizerPreset] = &[
    EqualizerPreset {
        id: "flat",
        label: "Ровный",
        preamp_db: 0.0,
        bands_db: [0.0; EQ_BAND_COUNT],
    },
    EqualizerPreset {
        id: "bass_boost",
        label: "Бас+",
        preamp_db: -2.0,
        bands_db: [6.0, 5.0, 3.5, 1.5, 0.0, 0.0, 0.0, 0.5, 1.0, 1.0],
    },
    EqualizerPreset {
        id: "vocal",
        label: "Вокал",
        preamp_db: -1.0,
        bands_db: [-2.0, -1.0, 0.0, 1.5, 3.5, 4.5, 3.5, 1.5, 0.0, -1.0],
    },
    EqualizerPreset {
        id: "rock",
        label: "Рок",
        preamp_db: -1.5,
        bands_db: [4.5, 3.5, 2.0, 0.0, -1.0, 0.5, 2.5, 4.0, 4.5, 4.0],
    },
    EqualizerPreset {
        id: "electronic",
        label: "Электроника",
        preamp_db: -2.0,
        bands_db: [5.5, 4.5, 2.0, 0.0, -1.5, 0.5, 2.0, 3.5, 4.5, 5.0],
    },
    EqualizerPreset {
        id: "pop",
        label: "Поп",
        preamp_db: -1.0,
        bands_db: [-1.0, 1.5, 3.0, 3.5, 2.0, 0.0, -1.0, -0.5, 1.5, 2.5],
    },
    EqualizerPreset {
        id: "jazz",
        label: "Джаз",
        preamp_db: -1.0,
        bands_db: [2.5, 2.0, 1.0, 1.5, -1.0, -1.0, 0.5, 2.0, 3.0, 3.5],
    },
    EqualizerPreset {
        id: "classical",
        label: "Классика",
        preamp_db: -1.0,
        bands_db: [3.5, 2.5, 1.5, 0.5, -0.5, 0.0, 1.0, 2.5, 3.5, 4.0],
    },
];

/// Persisted 10-band graphic equalizer configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EqualizerSettings {
    /// Whether the equalizer is active.
    pub enabled: bool,
    /// Active preset ID (`"flat"`, `"rock"`, ..., or `"custom"`).
    pub preset: String,
    /// Preamp gain in dB (`-12.0..=+12.0`).
    pub preamp_db: f32,
    /// Per-band gain in dB (`-12.0..=+12.0`).
    pub bands_db: [f32; EQ_BAND_COUNT],
}

impl Default for EqualizerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: "flat".to_owned(),
            preamp_db: 0.0,
            bands_db: [0.0; EQ_BAND_COUNT],
        }
    }
}

impl EqualizerSettings {
    /// Applies a built-in preset by ID and returns `true` if found.
    pub fn apply_preset(&mut self, preset_id: &str) -> bool {
        let Some(found) = EQUALIZER_PRESETS.iter().find(|p| p.id == preset_id) else {
            return false;
        };
        self.preset = found.id.to_owned();
        self.preamp_db = found.preamp_db;
        self.bands_db = found.bands_db;
        true
    }
}

/// User-configurable application settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// Preferred streaming audio quality (defaults to `Lossless` per owner decision).
    pub quality: QualityPreference,
    /// Disk chunk cache limit in MiB (default 2048 MiB = 2 GiB).
    pub cache_limit_mb: u32,
    /// Estimated current disk cache usage in MiB (for UI display).
    pub cache_used_mb: u32,
    /// Optional HTTP(S) proxy URL (e.g. `http://127.0.0.1:8080`).
    pub proxy_url: String,
    /// Enable EBU R128 loudness normalization + soft limiter.
    pub normalization_enabled: bool,
    /// Crossfade duration in milliseconds (`0` = gapless only).
    pub crossfade_ms: u32,
    /// Disable heavy blur/glow effects (useful on Linux WebKitGTK or low-power GPUs).
    pub simplified_visuals: bool,
    /// Minimize to the system tray instead of exiting when closing the window while playing.
    pub minimize_to_tray_on_close: bool,
    /// Enable Discord Rich Presence ("Listening to Dore") integration.
    pub discord_rpc_enabled: bool,
    /// Optional custom Discord Application ID (empty = use built-in default ID).
    pub discord_client_id: String,
    /// Customizable playback & volume keyboard shortcuts.
    pub hotkeys: HotkeySettings,
    /// 10-band graphic equalizer settings.
    pub equalizer: EqualizerSettings,
    /// Path to the rotating logs directory displayed in Settings.
    pub logs_dir: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            quality: QualityPreference::Lossless,
            cache_limit_mb: 2048,
            cache_used_mb: 142,
            proxy_url: String::new(),
            normalization_enabled: true,
            crossfade_ms: 0,
            simplified_visuals: false,
            minimize_to_tray_on_close: true,
            discord_rpc_enabled: true,
            discord_client_id: String::new(),
            hotkeys: HotkeySettings::default(),
            equalizer: EqualizerSettings::default(),
            logs_dir: default_logs_dir(),
        }
    }
}

/// Computes the default platform logs folder (`%LOCALAPPDATA%\dore\logs` on Windows).
#[must_use]
pub fn default_logs_dir() -> String {
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let mut p = std::path::PathBuf::from(local);
            p.push("dore");
            p.push("logs");
            return p.to_string_lossy().into_owned();
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            let mut p = std::path::PathBuf::from(xdg);
            p.push("dore");
            p.push("logs");
            return p.to_string_lossy().into_owned();
        }
        if let Some(home) = std::env::var_os("HOME") {
            let mut p = std::path::PathBuf::from(home);
            p.push(".local");
            p.push("share");
            p.push("dore");
            p.push("logs");
            return p.to_string_lossy().into_owned();
        }
    }
    "logs".to_owned()
}

/// Visual severity for transient UI toast messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// Informational message.
    Info,
    /// Successful operation confirmation.
    Success,
    /// Error or warning message.
    Error,
}

/// Transient toast notification displayed in the corner of the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastMessage {
    /// Monotonic unique ID for dismissal.
    pub id: u64,
    /// Visual tone.
    pub kind: ToastKind,
    /// User-facing text.
    pub message: String,
}

/// Main low-frequency UI state snapshot (excludes 10–60 Hz playback progress and spectrum).
#[derive(Debug, Clone, PartialEq)]
pub struct AppState {
    /// Yandex Music authentication state.
    pub auth: AuthStatus,
    /// Transport status.
    pub playback: PlaybackStatus,
    /// Currently loaded track, if any.
    pub current_track: Option<UnifiedTrack>,
    /// Active stream quality/codec label (e.g. `"FLAC · Lossless"`).
    pub active_codec_label: Option<String>,
    /// Output volume (`0.0..=1.0`).
    pub volume: f32,
    /// Mute flag.
    pub muted: bool,
    /// Queue repeat mode.
    pub repeat_mode: RepeatMode,
    /// Queue shuffle flag.
    pub shuffle: bool,
    /// Queue contents and active index.
    pub queue: QueueState,
    /// Unified search state.
    pub search: SearchState,
    /// Unified library & playlists state.
    pub library: LibraryState,
    /// Application settings.
    pub settings: AppSettings,
    /// Transient toast notifications.
    pub toasts: Vec<ToastMessage>,
    /// Active fault-simulation mode (for `MockCore` UI testing).
    pub fault_simulation: FaultSimulation,
    /// Whether the active core is simulated (`MockCore`) or live (`dore-core`).
    pub is_mock_audio: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            auth: AuthStatus::default(),
            playback: PlaybackStatus::default(),
            current_track: None,
            active_codec_label: None,
            volume: 0.8,
            muted: false,
            repeat_mode: RepeatMode::Off,
            shuffle: false,
            queue: QueueState::default(),
            search: SearchState::default(),
            library: LibraryState::default(),
            settings: AppSettings::default(),
            toasts: Vec::new(),
            fault_simulation: FaultSimulation::None,
            is_mock_audio: true,
        }
    }
}

/// Isolated "Моя волна" state snapshot.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WaveState {
    /// Whether "Моя волна" is currently active.
    pub active: bool,
    /// Whether the wave is using simulated local demo tracks (when signed out).
    pub demo_mode: bool,
    /// Session loading / ready / error status.
    pub status: LoadStatus,
    /// Active Rotor seeds.
    pub seeds: Vec<WaveSeed>,
    /// Active tuning parameters (diversity, mood/energy, language).
    pub settings: WaveSettings,
    /// Opaque Rotor session identifier, if active.
    pub session_id: Option<String>,
    /// Active Rotor `batch_id` for feedback attribution.
    pub current_batch_id: Option<String>,
    /// Number of queued upcoming tracks remaining in the wave.
    pub upcoming_count: usize,
    /// Human-readable description of the active vibe/recommendation.
    pub vibe_summary: Option<String>,
    /// Last sent Rotor feedback event description (diagnostic).
    pub last_feedback: Option<String>,
}

/// Health state of a single music provider.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProviderHealth {
    /// Operating normally.
    #[default]
    Healthy,
    /// Token missing or expired (`401`); user should sign in.
    AuthRequired,
    /// Circuit breaker open or transient upstream failures.
    Degraded(String),
    /// Network unavailable.
    Offline,
}

/// Health state of a core local subsystem (audio engine, storage).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SubsystemHealth {
    /// Real subsystem ready.
    #[default]
    Ready,
    /// Simulated subsystem (`MockCore` audio clock & synthetic spectrum).
    Simulated,
    /// Subsystem degraded and restarting under supervisor.
    Degraded(String),
}

/// Reachability classification for a remote provider API server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServerReachability {
    #[default]
    Unknown,
    Checking,
    Online,
    HighLatency,
    Unreachable,
}

/// Latest HTTP probe result (reachability + RTT latency) for a provider endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServerStatusSnapshot {
    pub status: ServerReachability,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
    pub checked_at_secs: Option<i64>,
}

/// Aggregated service health published to `HealthBanner`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceHealth {
    /// Yandex Music provider health.
    pub yandex: ProviderHealth,
    /// SoundCloud provider health.
    pub soundcloud: ProviderHealth,
    /// Yandex Music server reachability & RTT latency.
    pub yandex_server: ServerStatusSnapshot,
    /// SoundCloud server reachability & RTT latency.
    pub soundcloud_server: ServerStatusSnapshot,
    /// Audio engine health (`Simulated` in `MockCore`).
    pub audio_engine: SubsystemHealth,
    /// Global offline indicator.
    pub offline: bool,
    /// `true` when Safe Mode was triggered after 2+ consecutive startup crashes.
    pub safe_mode: bool,
    /// Path to an unacknowledged crash report from a previous run, if any.
    pub previous_crash_report: Option<String>,
}

impl Default for ServiceHealth {
    fn default() -> Self {
        Self {
            yandex: ProviderHealth::Healthy,
            soundcloud: ProviderHealth::Healthy,
            yandex_server: ServerStatusSnapshot::default(),
            soundcloud_server: ServerStatusSnapshot::default(),
            audio_engine: SubsystemHealth::Simulated,
            offline: false,
            safe_mode: false,
            previous_crash_report: None,
        }
    }
}

/// Isolated playback progress signal (updated at ~10–15 Hz; subscribed only by seek bars).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PlaybackProgress {
    /// Current playback position in milliseconds.
    pub position_ms: u64,
    /// Total active track duration in milliseconds.
    pub duration_ms: u64,
    /// Normalized buffered fraction (`0.0..=1.0`).
    pub buffered_ratio: f32,
    /// Whether playback is actively advancing.
    pub is_playing: bool,
}

/// Isolated 60 Hz audio spectrum telemetry (subscribed only by `<canvas>` spectrum & My Wave orb).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpectrumBins {
    /// 32 normalized logarithmic frequency bands (`0.0..=1.0`).
    pub bins: [f32; SPECTRUM_BAND_COUNT],
    /// Smoothed low-frequency bass energy (`0.0..=1.0`) driving `--bass-energy`.
    pub bass_energy: f32,
    /// Whether audio energy is currently active.
    pub is_active: bool,
}

impl Default for SpectrumBins {
    fn default() -> Self {
        Self {
            bins: [0.0; SPECTRUM_BAND_COUNT],
            bass_energy: 0.0,
            is_active: false,
        }
    }
}

/// Unified handle bridging Dioxus UI and the core runtime (`MockCore` in Block B, real `dore-core` in Block C).
pub trait CoreHandle: Send + Sync {
    /// Dispatches a [`UiCommand`] asynchronously to the core actor.
    fn send(&self, cmd: UiCommand) -> Result<(), CoreCommandError>;

    /// Subscribes to low-frequency [`AppState`] updates.
    fn subscribe_app_state(&self) -> watch::Receiver<AppState>;

    /// Subscribes to [`WaveState`] updates.
    fn subscribe_wave_state(&self) -> watch::Receiver<WaveState>;

    /// Subscribes to [`ServiceHealth`] updates for `HealthBanner`.
    fn subscribe_health(&self) -> watch::Receiver<ServiceHealth>;

    /// Subscribes to ~10–15 Hz [`PlaybackProgress`] telemetry (seek bar only).
    fn subscribe_progress(&self) -> watch::Receiver<PlaybackProgress>;

    /// Subscribes to 60 Hz [`SpectrumBins`] telemetry (canvas spectrum & orb bass pulse only).
    fn subscribe_spectrum(&self) -> watch::Receiver<SpectrumBins>;
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn app_settings_deserializes_legacy_json_without_equalizer() {
        let legacy = r#"{"quality":"high","cache_limit_mb":1024}"#;
        let parsed: AppSettings = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.quality, QualityPreference::High);
        assert_eq!(parsed.cache_limit_mb, 1024);
        assert_eq!(parsed.equalizer, EqualizerSettings::default());
    }

    #[test]
    fn equalizer_settings_apply_preset_updates_bands_and_preamp() {
        let mut eq = EqualizerSettings::default();
        assert!(eq.apply_preset("rock"));
        assert_eq!(eq.preset, "rock");
        assert!((eq.preamp_db - (-1.5)).abs() < 1e-6);
        assert!((eq.bands_db[0] - 4.5).abs() < 1e-6);
        assert!(!eq.apply_preset("nonexistent"));
    }
}
