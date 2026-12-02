#![forbid(unsafe_code)]
//! Core application runtime contract (`UiCommand`, state snapshots, `CoreHandle`),
//! [`MockCore`] for UI testing, and the live Block C runtime ([`DoreCore`], [`Supervisor`],
//! [`StreamResolver`], [`QueueManager`], [`RotorWaveController`], [`LibrarySyncEngine`]).

pub mod contract;
pub mod mock;
pub mod queue;
pub mod resolver;
pub mod runtime;
pub mod supervisor;
pub mod sync;
pub mod wave;

pub use contract::{
    ActivePlaylistState, AppSettings, AppState, AuthStatus, CoreCommandError, CoreHandle,
    EQ_BAND_COUNT, EQ_BAND_LABELS, EQUALIZER_PRESETS, EqualizerPreset, EqualizerSettings,
    FaultSimulation, HotkeySettings, LibraryState, LoadStatus, PlaybackProgress, PlaybackStatus,
    ProviderHealth, QueueMode, QueueState, RepeatMode, SPECTRUM_BAND_COUNT, SearchState,
    ServerReachability, ServerStatusSnapshot, ServiceHealth, SpectrumBins, SubsystemHealth,
    ToastKind, ToastMessage, UiCommand, WaveState, default_logs_dir, detect_playlist_url_provider,
};
pub use mock::{MockCore, MockCoreProviders, TokenPersistence};
pub use queue::{
    FailureDecision, MAX_CONSECUTIVE_FAILURES, PRELOAD_LEAD_MS, PersistedPlaybackSession,
    QueueManager, SAVED_SESSION_STATE_KEY, WAVE_REFILL_THRESHOLD,
};
pub use resolver::{StreamResolver, format_codec_label, quality_fallback_ladder};
pub use runtime::{
    CrashAckFn, DoreCore, DoreCoreConfig, DoreCoreDependencies, ProviderBundle, ProxyRebuildFn,
    SoundCloudClientIdGetter, SoundCloudClientIdInvalidator,
};
pub use supervisor::{
    BACKOFF_RESET_AFTER, HealthCallback, INITIAL_BACKOFF, MAX_BACKOFF, ServiceStatusEvent,
    Supervisor,
};
pub use sync::{CLOUD_SYNC_INTERVAL, LibrarySyncEngine, SyncEvent};
pub use wave::{
    FEEDBACK_MAX_AGE, FeedbackAuthCallback, FeedbackSender, QueuedFeedback, RotorWaveController,
    WAVE_BATCH_MAX_RETRIES, WAVE_CLIENT_FROM_KEY, format_wave_vibe_summary, run_feedback_worker,
};
