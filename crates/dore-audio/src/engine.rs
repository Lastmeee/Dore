//! Production streaming audio engine (`AudioEngine` / `AudioEngineHandle`):
//! - Lock-free `rtrb` + `cpal` real-time output (zero allocs/locks/logging; silence on underrun)
//! - Non-blocking async track & `PrepareNext` preloading (zero underruns during 15s gapless prep)
//! - Sample-accurate gapless transitions & equal-power crossfade (`crossfade_ms`)
//! - `rubato` FFT resampling, EBU R128 normalization, SoundCloud loudness metering, soft limiter
//! - Output-synchronized position telemetry & 60 Hz 32-band `rustfft` analyzer (pauses when hidden)
//! - Output device hot-swap / unplug auto-recovery & 10-second playback watchdog timer

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use dore_domain::{ContainerHint, Loudness, ResolvedStream, StreamSource, TrackUri};
use dore_net::NetClient;
use rtrb::{Consumer, Producer, RingBuffer};
use tokio::runtime::Handle;
use tokio::sync::{mpsc as tokio_mpsc, watch};

use crate::analyzer::{SpectrumAnalyzer, SpectrumSnapshot};
use crate::chunk_store::{
    ChunkStore, ChunkStoreConfig, DEFAULT_DISK_CACHE_BYTES, DEFAULT_RAM_CACHE_BYTES,
};
use crate::decoder::{AudioDecoderSession, AudioError, DecodedStreamInfo};
use crate::dsp::{
    DspResampler, EqualizerParams, GainAndLimiter, GraphicEqualizer, LoudnessMeter,
    compute_normalization_gain,
};
use crate::fetcher::{
    DEFAULT_CHUNK_WAIT_TIMEOUT, NoopReResolver, ProgressiveStreamSession, StreamReResolver,
    StreamRuntimeHooks,
};
use crate::hls::HlsAudioStream;

/// Telemetry update period (~12.5 Hz -> every 80 ms, matching architecture section 12).
const TELEMETRY_PERIOD: Duration = Duration::from_millis(80);

/// Analyzer update period (~60 Hz -> every 16 ms).
const ANALYZER_PERIOD: Duration = Duration::from_millis(16);

/// Interval between checks for OS default output device changes (unplugged headphones, etc.).
const DEVICE_POLL_INTERVAL: Duration = Duration::from_millis(1200);

/// Default playback stall watchdog threshold (architecture section 2.4: `10s`).
pub const DEFAULT_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(10);

/// Isolated ~12 Hz playback progress telemetry calculated from actually-output audio frames.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PlaybackTelemetry {
    /// Current playback position in milliseconds (derived from DAC-output frames).
    pub position_ms: u64,
    /// Active track duration in milliseconds.
    pub duration_ms: u64,
    /// Normalized buffered fraction (`0.0..=1.0`).
    pub buffered_ratio: f32,
    /// Whether playback is actively running.
    pub is_playing: bool,
    /// Whether playback is paused waiting for stream chunks / underrun.
    pub is_buffering: bool,
}

/// Source media payload passed to [`AudioEngineHandle::load_and_play`] / [`AudioEngineHandle::prepare_next`].
#[derive(Debug, Clone)]
pub enum AudioInputSource {
    /// Resolved remote progressive or HLS stream.
    Resolved(ResolvedStream),
    /// In-memory encoded audio file bytes (MP3, AAC/M4A, FLAC, flac-mp4, Ogg Opus).
    LocalBytes {
        /// Encoded file bytes.
        bytes: Bytes,
        /// Optional container hint.
        container_hint: Option<ContainerHint>,
        /// Optional extension hint (e.g. `"flac"`, `"mp3"`, `"opus"`).
        extension_hint: Option<String>,
    },
    /// Local or offline-downloaded audio file on disk (zero-copy seekable `std::fs::File`).
    LocalFile {
        /// Path to the audio file on disk.
        path: PathBuf,
        /// Optional container hint.
        container_hint: Option<ContainerHint>,
        /// Optional extension hint (e.g. `"flac"`, `"mp3"`, `"opus"`).
        extension_hint: Option<String>,
    },
}

/// Request descriptor for opening a track on the audio engine.
#[derive(Debug, Clone)]
pub struct TrackLoadRequest {
    /// Canonical track URI.
    pub track_uri: TrackUri,
    /// Encoded audio source (remote stream or local bytes).
    pub source: AudioInputSource,
    /// Catalog duration fallback if container headers omit duration.
    pub duration_hint: Option<Duration>,
    /// Known EBU R128 loudness (Yandex `r128` or previously measured SoundCloud LUFS).
    pub loudness: Option<Loudness>,
}

/// Lifecycle events emitted by [`AudioEngine`] to `dore-core`.
#[derive(Debug, Clone)]
pub enum AudioEvent {
    /// Track opened and probed cleanly.
    TrackLoaded {
        /// Loaded track URI.
        track_uri: TrackUri,
        /// Probed stream parameters.
        info: DecodedStreamInfo,
        /// Effective track duration in milliseconds.
        duration_ms: u64,
    },
    /// Stream buffering / underrun state changed.
    BufferingChanged(bool),
    /// Active track reached natural EOF.
    TrackFinished {
        /// Track that finished playing.
        track_uri: TrackUri,
        /// Actual listened time in milliseconds.
        listened_ms: u64,
        /// Estimated integrated LUFS measured over playback (for SoundCloud loudness persistence).
        measured_lufs: Option<f32>,
        /// If a pre-prepared next track transitioned seamlessly (gapless/crossfade), its URI.
        transitioned_to_next: Option<TrackUri>,
    },
    /// Active or loading track failed with a recoverable error (caller may skip or pause after 3).
    TrackError {
        /// Track that failed.
        track_uri: TrackUri,
        /// User-facing error description.
        error: String,
    },
    /// Output device changed or recovered after unplugging/reconnecting audio hardware.
    OutputDeviceChanged {
        /// Name of the newly active output device.
        device_name: String,
    },
    /// Watchdog detected a >10s stall while playing and restarted the output pipeline.
    WatchdogTriggered {
        /// Track being restarted.
        track_uri: TrackUri,
        /// Position resumed from.
        position_ms: u64,
    },
    /// Disk chunk cache usage changed (e.g. after clear or limit change).
    CacheUsageChanged {
        /// Current disk cache size in bytes.
        used_bytes: u64,
    },
}

/// Startup configuration for [`AudioEngine`].
#[derive(Debug, Clone)]
pub struct AudioEngineConfig {
    /// Optional disk cache directory for encrypted chunks (`None` = RAM-only).
    pub cache_dir: Option<PathBuf>,
    /// RAM LRU chunk cache limit in bytes (default `64 MiB`).
    pub ram_cache_bytes: u64,
    /// Disk LRU chunk cache limit in bytes (default `2 GiB`).
    pub disk_cache_bytes: u64,
    /// Initial linear output volume (`0.0..=1.0`).
    pub initial_volume: f32,
    /// Enable EBU R128 loudness normalization + soft limiter.
    pub normalization_enabled: bool,
    /// Crossfade duration in milliseconds (`0` = gapless only).
    pub crossfade_ms: u32,
    /// When `true`, uses an internal headless virtual audio sink instead of OS `cpal` hardware
    /// (deterministic for CI and integration tests).
    pub headless: bool,
    /// Playback stall watchdog timeout (default `10s`).
    pub watchdog_timeout: Duration,
    /// Maximum time the decoder blocks waiting for an uncached chunk/segment during an internet drop
    /// before failing the track (default `45s`).
    pub chunk_wait_timeout: Duration,
    /// 10-band graphic equalizer settings.
    pub equalizer: EqualizerParams,
}

impl Default for AudioEngineConfig {
    fn default() -> Self {
        Self {
            cache_dir: None,
            ram_cache_bytes: DEFAULT_RAM_CACHE_BYTES,
            disk_cache_bytes: DEFAULT_DISK_CACHE_BYTES,
            initial_volume: 0.8,
            normalization_enabled: true,
            crossfade_ms: 0,
            headless: false,
            watchdog_timeout: DEFAULT_WATCHDOG_TIMEOUT,
            chunk_wait_timeout: DEFAULT_CHUNK_WAIT_TIMEOUT,
            equalizer: EqualizerParams::default(),
        }
    }
}

enum EngineCommand {
    LoadAndPlay {
        request: TrackLoadRequest,
        start_paused: bool,
        start_position: Duration,
    },
    PrepareNext {
        request: TrackLoadRequest,
    },
    ClearPreparedNext,
    Play,
    Pause,
    Stop,
    Seek(Duration),
    SetVolume(f32),
    SetMuted(bool),
    SetNormalization(bool),
    SetCrossfadeMs(u32),
    SetEqualizer(EqualizerParams),
    SetCacheLimitBytes(u64),
    ClearCache,
    UpdateNetClient(NetClient),
    WakePrefetch,
    ReopenOutputDevice,
    InternalDeckOpened {
        generation: u64,
        is_next: bool,
        start_paused: bool,
        start_position: Duration,
        result: Box<Result<OpenedDeck, (TrackUri, String)>>,
    },
    Shutdown,
}

/// Thread-safe handle for controlling a running [`AudioEngine`].
#[derive(Clone)]
pub struct AudioEngineHandle {
    cmd_tx: mpsc::Sender<EngineCommand>,
    store: ChunkStore,
    telemetry_rx: watch::Receiver<PlaybackTelemetry>,
    spectrum_rx: watch::Receiver<SpectrumSnapshot>,
    alive: Arc<AtomicBool>,
    window_visible: Arc<AtomicBool>,
    rt_state: Arc<SharedRtState>,
    abort_wait_seq: Arc<AtomicU64>,
    _lifetime: Arc<EngineLifetime>,
}

struct EngineLifetime {
    cmd_tx: mpsc::Sender<EngineCommand>,
    engine_thread: Mutex<Option<JoinHandle<()>>>,
    analyzer_thread: Mutex<Option<JoinHandle<()>>>,
    analyzer_stop: Arc<AtomicBool>,
    abort_wait_seq: Arc<AtomicU64>,
}

impl Drop for EngineLifetime {
    fn drop(&mut self) {
        self.analyzer_stop.store(true, Ordering::Release);
        self.abort_wait_seq.fetch_add(1, Ordering::AcqRel);
        let _ = self.cmd_tx.send(EngineCommand::Shutdown);
        if let Ok(mut guard) = self.engine_thread.lock()
            && let Some(jh) = guard.take()
        {
            let _ = jh.join();
        }
        if let Ok(mut guard) = self.analyzer_thread.lock()
            && let Some(jh) = guard.take()
        {
            let _ = jh.join();
        }
    }
}

impl AudioEngineHandle {
    /// Spawns a new streaming audio engine (`engine` + `analyzer` OS threads) and returns
    /// `(handle, events_rx)`.
    pub fn spawn(
        config: AudioEngineConfig,
        net: NetClient,
        runtime: Handle,
        re_resolver: Option<Arc<dyn StreamReResolver>>,
    ) -> Result<(Self, tokio_mpsc::UnboundedReceiver<AudioEvent>), AudioError> {
        let store = ChunkStore::new(ChunkStoreConfig {
            ram_limit_bytes: config.ram_cache_bytes,
            disk_dir: config.cache_dir.clone(),
            disk_limit_bytes: config.disk_cache_bytes,
        });
        let resolver: Arc<dyn StreamReResolver> =
            re_resolver.unwrap_or_else(|| Arc::new(NoopReResolver));

        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCommand>();
        let (event_tx, event_rx) = tokio_mpsc::unbounded_channel::<AudioEvent>();
        let (telemetry_tx, telemetry_rx) = watch::channel(PlaybackTelemetry::default());
        let (spectrum_tx, spectrum_rx) = watch::channel(SpectrumSnapshot::default());

        let alive = Arc::new(AtomicBool::new(true));
        let window_visible = Arc::new(AtomicBool::new(true));
        let analyzer_stop = Arc::new(AtomicBool::new(false));
        let abort_wait_seq = Arc::new(AtomicU64::new(0));
        let shared_rt = Arc::new(SharedRtState::new());

        // Lock-free tap ring buffer from `cpal` RT callback -> analyzer thread (~16384 mono samples)
        let (tap_tx, tap_rx) = RingBuffer::<f32>::new(16_384);
        let tap_holder = Arc::new(Mutex::new(Some(tap_rx)));

        let analyzer_thread = {
            let stop_flag = Arc::clone(&analyzer_stop);
            let vis_flag = Arc::clone(&window_visible);
            let rt_state = Arc::clone(&shared_rt);
            let tap_rx_holder = Arc::clone(&tap_holder);
            let spec_tx = spectrum_tx;

            std::thread::Builder::new()
                .name("dore-audio-analyzer".to_owned())
                .spawn(move || {
                    run_analyzer_thread(stop_flag, vis_flag, rt_state, tap_rx_holder, spec_tx);
                })
                .map_err(|err| AudioError::OutputDevice(format!("analyzer thread error: {err}")))?
        };

        let engine_thread = {
            let alive_flag = Arc::clone(&alive);
            let bg_cmd_tx = cmd_tx.clone();
            let bg_store = store.clone();
            let rt_state = Arc::clone(&shared_rt);
            let tap_rx_slot = Arc::clone(&tap_holder);
            let bg_abort_seq = Arc::clone(&abort_wait_seq);

            std::thread::Builder::new()
                .name("dore-audio-engine".to_owned())
                .spawn(move || {
                    let mut worker = AudioEngineWorker::new(
                        config,
                        net,
                        runtime,
                        bg_store,
                        resolver,
                        bg_cmd_tx,
                        event_tx,
                        telemetry_tx,
                        rt_state,
                        bg_abort_seq,
                        tap_tx,
                        tap_rx_slot,
                    );
                    worker.run(cmd_rx);
                    alive_flag.store(false, Ordering::Release);
                })
                .map_err(|err| AudioError::OutputDevice(format!("engine thread error: {err}")))?
        };

        let lifetime = Arc::new(EngineLifetime {
            cmd_tx: cmd_tx.clone(),
            engine_thread: Mutex::new(Some(engine_thread)),
            analyzer_thread: Mutex::new(Some(analyzer_thread)),
            analyzer_stop,
            abort_wait_seq: Arc::clone(&abort_wait_seq),
        });

        Ok((
            Self {
                cmd_tx,
                store,
                telemetry_rx,
                spectrum_rx,
                alive,
                window_visible,
                rt_state: shared_rt,
                abort_wait_seq,
                _lifetime: lifetime,
            },
            event_rx,
        ))
    }

    /// Loads `request` and begins playback (or starts paused at `start_position`, e.g. on restore).
    pub fn load_and_play(
        &self,
        request: TrackLoadRequest,
        start_paused: bool,
        start_position: Duration,
    ) {
        self.rt_state.playing.store(false, Ordering::Release);
        self.abort_wait_seq.fetch_add(1, Ordering::AcqRel);
        let _ = self.cmd_tx.send(EngineCommand::LoadAndPlay {
            request,
            start_paused,
            start_position,
        });
    }

    /// Preloads and warms the decoder for the next track (called ~15s before current EOF).
    pub fn prepare_next(&self, request: TrackLoadRequest) {
        let _ = self.cmd_tx.send(EngineCommand::PrepareNext { request });
    }

    /// Discards any previously preloaded next track (e.g. when user changes queue order).
    pub fn clear_prepared_next(&self) {
        let _ = self.cmd_tx.send(EngineCommand::ClearPreparedNext);
    }

    /// Resumes playback.
    pub fn play(&self) {
        let _ = self.cmd_tx.send(EngineCommand::Play);
    }

    /// Pauses playback immediately.
    pub fn pause(&self) {
        self.rt_state.playing.store(false, Ordering::Release);
        let _ = self.cmd_tx.send(EngineCommand::Pause);
    }

    /// Stops playback and unloads active & prepared decks.
    pub fn stop(&self) {
        self.rt_state.playing.store(false, Ordering::Release);
        self.abort_wait_seq.fetch_add(1, Ordering::AcqRel);
        let _ = self.cmd_tx.send(EngineCommand::Stop);
    }

    /// Seeks the active track to `position`.
    pub fn seek(&self, position: Duration) {
        let _ = self.cmd_tx.send(EngineCommand::Seek(position));
    }

    /// Replaces the engine's HTTP client (e.g. after live proxy reconfiguration in Settings).
    pub fn update_net_client(&self, net: NetClient) {
        let _ = self.cmd_tx.send(EngineCommand::UpdateNetClient(net));
    }

    /// Wakes any sleeping background chunk prefetch task immediately (e.g. on user Retry).
    pub fn wake_prefetch(&self) {
        let _ = self.cmd_tx.send(EngineCommand::WakePrefetch);
    }

    /// Forces an immediate output device reopen at the current playback position
    /// (used for manual recovery and deterministic device hot-swap verification).
    pub fn reopen_output_device(&self) {
        let _ = self.cmd_tx.send(EngineCommand::ReopenOutputDevice);
    }

    /// Sets linear volume (`0.0..=1.0`).
    pub fn set_volume(&self, volume: f32) {
        let _ = self.cmd_tx.send(EngineCommand::SetVolume(volume.clamp(0.0, 1.0)));
    }

    /// Sets audio mute flag.
    pub fn set_muted(&self, muted: bool) {
        let _ = self.cmd_tx.send(EngineCommand::SetMuted(muted));
    }

    /// Toggles EBU R128 loudness normalization.
    pub fn set_normalization(&self, enabled: bool) {
        let _ = self.cmd_tx.send(EngineCommand::SetNormalization(enabled));
    }

    /// Sets crossfade duration in milliseconds (`0` = gapless only).
    pub fn set_crossfade_ms(&self, ms: u32) {
        let _ = self.cmd_tx.send(EngineCommand::SetCrossfadeMs(ms));
    }

    /// Updates 10-band graphic equalizer parameters live.
    pub fn set_equalizer(&self, params: EqualizerParams) {
        let _ = self.cmd_tx.send(EngineCommand::SetEqualizer(params));
    }

    /// Informs the analyzer whether the desktop window is visible (pauses FFT when minimized/hidden).
    pub fn set_window_visible(&self, visible: bool) {
        self.window_visible.store(visible, Ordering::Release);
    }

    /// Updates disk chunk cache limit in MiB.
    pub fn set_cache_limit_mb(&self, limit_mb: u32) {
        let bytes = u64::from(limit_mb).saturating_mul(1024 * 1024);
        let _ = self.cmd_tx.send(EngineCommand::SetCacheLimitBytes(bytes));
    }

    /// Clears RAM and disk chunk cache immediately.
    pub fn clear_cache(&self) {
        let _ = self.cmd_tx.send(EngineCommand::ClearCache);
    }

    /// Returns current disk cache usage in bytes.
    #[must_use]
    pub fn cache_used_bytes(&self) -> u64 {
        self.store.disk_used_bytes()
    }

    /// Returns `true` if the engine OS thread is still alive.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Subscribes to ~12 Hz output-accurate playback telemetry.
    #[must_use]
    pub fn subscribe_telemetry(&self) -> watch::Receiver<PlaybackTelemetry> {
        self.telemetry_rx.clone()
    }

    /// Subscribes to 60 Hz 32-band FFT spectrum telemetry.
    #[must_use]
    pub fn subscribe_spectrum(&self) -> watch::Receiver<SpectrumSnapshot> {
        self.spectrum_rx.clone()
    }
}

// ============================================================================
// Unified Track Stream Abstraction (Progressive / HLS / LocalBytes)
// ============================================================================

enum TrackStreamKind {
    Progressive {
        session: ProgressiveStreamSession,
        decoder: AudioDecoderSession,
    },
    Hls(Box<HlsAudioStream>),
    LocalBytes {
        bytes: Bytes,
        container_hint: Option<ContainerHint>,
        extension_hint: Option<String>,
        decoder: AudioDecoderSession,
    },
    LocalFile {
        path: PathBuf,
        container_hint: Option<ContainerHint>,
        extension_hint: Option<String>,
        decoder: AudioDecoderSession,
    },
}

struct OpenedDeck {
    track_uri: TrackUri,
    stream: TrackStreamKind,
    info: DecodedStreamInfo,
    duration_ms: u64,
    loudness: Option<Loudness>,
    base_position_ms: u64,
    /// Total output frames pushed from this deck since load/seek.
    pushed_frames: u64,
    /// Total active playback time listened on this deck (milliseconds).
    listened_ms: u64,
    resampler: Option<DspResampler>,
    loudness_meter: LoudnessMeter,
    eof: bool,
    /// Leftover resampled output samples not yet pushed into `rtrb`.
    staging_pcm: Vec<f32>,
    staging_cursor: usize,
}

impl OpenedDeck {
    fn open(
        request: TrackLoadRequest,
        net: &NetClient,
        runtime: &Handle,
        store: &ChunkStore,
        re_resolver: &Arc<dyn StreamReResolver>,
        hooks: StreamRuntimeHooks,
    ) -> Result<Self, AudioError> {
        let (stream, info) = match request.source {
            AudioInputSource::LocalBytes {
                bytes,
                container_hint,
                extension_hint,
            } => {
                let dec = AudioDecoderSession::open(
                    Box::new(Cursor::new(bytes.clone())),
                    container_hint,
                    extension_hint.as_deref(),
                )?;
                let info = dec.info().clone();
                (
                    TrackStreamKind::LocalBytes {
                        bytes,
                        container_hint,
                        extension_hint,
                        decoder: dec,
                    },
                    info,
                )
            }
            AudioInputSource::LocalFile {
                path,
                container_hint,
                extension_hint,
            } => {
                let file = std::fs::File::open(&path).map_err(|e| AudioError::Io(e.to_string()))?;
                let dec = AudioDecoderSession::open(
                    Box::new(file),
                    container_hint,
                    extension_hint.as_deref(),
                )?;
                let info = dec.info().clone();
                (
                    TrackStreamKind::LocalFile {
                        path,
                        container_hint,
                        extension_hint,
                        decoder: dec,
                    },
                    info,
                )
            }
            AudioInputSource::Resolved(resolved) => match &resolved.source {
                StreamSource::Progressive { .. } => {
                    let sess = ProgressiveStreamSession::open_with_hooks(
                        net.clone(),
                        runtime.clone(),
                        store.clone(),
                        request.track_uri.clone(),
                        resolved,
                        Arc::clone(re_resolver),
                        hooks,
                    )?;
                    let media_source = sess.create_media_source();
                    let dec = AudioDecoderSession::open(
                        Box::new(media_source),
                        Some(sess.container()),
                        None,
                    )?;
                    let info = dec.info().clone();
                    (
                        TrackStreamKind::Progressive {
                            session: sess,
                            decoder: dec,
                        },
                        info,
                    )
                }
                StreamSource::Hls { .. } => {
                    let hls = HlsAudioStream::open_with_hooks(
                        net.clone(),
                        runtime.clone(),
                        store.clone(),
                        request.track_uri.clone(),
                        resolved,
                        Arc::clone(re_resolver),
                        hooks,
                    )?;
                    let info = hls.info().clone();
                    (TrackStreamKind::Hls(Box::new(hls)), info)
                }
            },
        };

        let duration_ms = info
            .duration
            .or(request.duration_hint)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));

        Ok(Self {
            track_uri: request.track_uri,
            stream,
            info,
            duration_ms,
            loudness: request.loudness,
            base_position_ms: 0,
            pushed_frames: 0,
            listened_ms: 0,
            resampler: None,
            loudness_meter: LoudnessMeter::default(),
            eof: false,
            staging_pcm: Vec::with_capacity(8192),
            staging_cursor: 0,
        })
    }

    fn buffered_ratio(&self) -> f32 {
        match &self.stream {
            TrackStreamKind::Progressive { session, .. } => session.buffered_ratio(),
            TrackStreamKind::Hls(hls) => hls.buffered_ratio(),
            TrackStreamKind::LocalBytes { .. } | TrackStreamKind::LocalFile { .. } => 1.0,
        }
    }

    fn is_buffering(&self) -> bool {
        match &self.stream {
            TrackStreamKind::Progressive { session, .. } => session.is_buffering(),
            TrackStreamKind::Hls(hls) => hls.is_buffering(),
            TrackStreamKind::LocalBytes { .. } | TrackStreamKind::LocalFile { .. } => false,
        }
    }

    fn seek(&mut self, target: Duration) -> Result<Duration, AudioError> {
        let actual = match &mut self.stream {
            TrackStreamKind::Progressive { session, decoder } => match decoder.seek(target) {
                Ok(pos) => pos,
                Err(_) => {
                    // Handle symphonia `isomp4` post-EOF seek quirk (architecture section 10.3):
                    // reopen FormatReader on a fresh cursor sharing the exact same ChunkStore!
                    let media = session.create_media_source();
                    let mut reopened = AudioDecoderSession::open(
                        Box::new(media),
                        Some(session.container()),
                        None,
                    )?;
                    let pos = if target > Duration::ZERO {
                        reopened.seek(target)?
                    } else {
                        Duration::ZERO
                    };
                    *decoder = reopened;
                    pos
                }
            },
            TrackStreamKind::Hls(hls) => hls.seek(target)?,
            TrackStreamKind::LocalBytes {
                bytes,
                container_hint,
                extension_hint,
                decoder,
            } => match decoder.seek(target) {
                Ok(pos) => pos,
                Err(_) => {
                    let mut reopened = AudioDecoderSession::open(
                        Box::new(Cursor::new(bytes.clone())),
                        *container_hint,
                        extension_hint.as_deref(),
                    )?;
                    let pos = if target > Duration::ZERO {
                        reopened.seek(target)?
                    } else {
                        Duration::ZERO
                    };
                    *decoder = reopened;
                    pos
                }
            },
            TrackStreamKind::LocalFile {
                path,
                container_hint,
                extension_hint,
                decoder,
            } => match decoder.seek(target) {
                Ok(pos) => pos,
                Err(_) => {
                    let file =
                        std::fs::File::open(path).map_err(|e| AudioError::Io(e.to_string()))?;
                    let mut reopened = AudioDecoderSession::open(
                        Box::new(file),
                        *container_hint,
                        extension_hint.as_deref(),
                    )?;
                    let pos = if target > Duration::ZERO {
                        reopened.seek(target)?
                    } else {
                        Duration::ZERO
                    };
                    *decoder = reopened;
                    pos
                }
            },
        };

        self.base_position_ms = u64::try_from(actual.as_millis()).unwrap_or(0);
        self.pushed_frames = 0;
        self.eof = false;
        self.staging_pcm.clear();
        self.staging_cursor = 0;
        if let Some(r) = &mut self.resampler {
            r.reset();
        }
        Ok(actual)
    }

    /// Refills `self.staging_pcm` with resampled output-format interleaved `f32` samples.
    fn fill_staging(&mut self, out_rate: u32, out_channels: usize, raw_buf: &mut Vec<f32>) -> Result<bool, AudioError> {
        if self.staging_cursor < self.staging_pcm.len() {
            return Ok(true);
        }
        self.staging_pcm.clear();
        self.staging_cursor = 0;

        if self.eof {
            return Ok(false);
        }

        loop {
            let produced = match &mut self.stream {
                TrackStreamKind::Progressive { decoder, .. } => {
                    let ok = decoder.next_pcm_f32(raw_buf)?;
                    if ok {
                        self.info.sample_rate = decoder.info().sample_rate;
                        self.info.channels = decoder.info().channels;
                    }
                    ok
                }
                TrackStreamKind::Hls(hls) => {
                    let ok = hls.next_pcm_f32(raw_buf)?;
                    if ok {
                        self.info.sample_rate = hls.info().sample_rate;
                        self.info.channels = hls.info().channels;
                    }
                    ok
                }
                TrackStreamKind::LocalBytes { decoder, .. }
                | TrackStreamKind::LocalFile { decoder, .. } => {
                    let ok = decoder.next_pcm_f32(raw_buf)?;
                    if ok {
                        self.info.sample_rate = decoder.info().sample_rate;
                        self.info.channels = decoder.info().channels;
                    }
                    ok
                }
            };

            if !produced {
                self.eof = true;
                if let Some(r) = &mut self.resampler {
                    r.flush(&mut self.staging_pcm);
                }
                return Ok(!self.staging_pcm.is_empty());
            }

            // Measure pre-volume decoded audio for SoundCloud integrated loudness persistence
            self.loudness_meter.push(raw_buf);

            let in_rate = self.info.sample_rate.max(8_000);
            let in_ch = self.info.channels.max(1);
            let needs_new = self
                .resampler
                .as_ref()
                .is_none_or(|r| !r.matches(in_rate, in_ch, out_rate, out_channels));
            if needs_new {
                self.resampler = Some(DspResampler::new(in_rate, in_ch, out_rate, out_channels));
            }

            if let Some(r) = &mut self.resampler {
                r.process(raw_buf, &mut self.staging_pcm);
            }
            if !self.staging_pcm.is_empty() {
                return Ok(true);
            }
        }
    }

    fn close(&mut self) {
        match &mut self.stream {
            TrackStreamKind::Progressive { session, .. } => session.close(),
            TrackStreamKind::Hls(hls) => hls.close(),
            TrackStreamKind::LocalBytes { .. } | TrackStreamKind::LocalFile { .. } => {}
        }
    }

    fn update_net(&mut self, net: NetClient) {
        match &mut self.stream {
            TrackStreamKind::Progressive { session, .. } => session.update_net(net),
            TrackStreamKind::Hls(hls) => hls.update_net(net),
            TrackStreamKind::LocalBytes { .. } | TrackStreamKind::LocalFile { .. } => {}
        }
    }

    fn wake_prefetch(&self) {
        if let TrackStreamKind::Progressive { session, .. } = &self.stream {
            session.wake_prefetch();
        }
    }
}

// ============================================================================
// Shared Lock-Free Real-Time State + Output Sink (`cpal` or Headless)
// ============================================================================

struct SharedRtState {
    playing: AtomicBool,
    flush_requested: AtomicBool,
    played_frames: AtomicU64,
    underrun: AtomicBool,
    device_error: AtomicBool,
    sample_rate: AtomicU32,
}

impl SharedRtState {
    fn new() -> Self {
        Self {
            playing: AtomicBool::new(false),
            flush_requested: AtomicBool::new(false),
            played_frames: AtomicU64::new(0),
            underrun: AtomicBool::new(false),
            device_error: AtomicBool::new(false),
            sample_rate: AtomicU32::new(48_000),
        }
    }
}

enum OutputBackend {
    Cpal {
        _stream: cpal::Stream,
        device_name: String,
    },
    Headless {
        stop: Arc<AtomicBool>,
        join: Option<JoinHandle<()>>,
    },
}

impl Drop for OutputBackend {
    fn drop(&mut self) {
        if let Self::Headless { stop, join } = self {
            stop.store(true, Ordering::Release);
            if let Some(jh) = join.take() {
                let _ = jh.join();
            }
        }
    }
}

struct ActiveOutput {
    backend: OutputBackend,
    producer: Producer<f32>,
    sample_rate: u32,
    channels: usize,
}

impl ActiveOutput {
    fn open(
        headless: bool,
        rt_state: Arc<SharedRtState>,
        tap_tx: Producer<f32>,
    ) -> Result<Self, AudioError> {
        if headless {
            return Ok(Self::open_headless(rt_state, tap_tx));
        }

        match Self::open_cpal(Arc::clone(&rt_state), tap_tx) {
            Ok(out) => Ok(out),
            Err((err, recovered_tap)) => {
                tracing::warn!(
                    error = %err,
                    "OS audio output device unavailable; degrading to headless sink until device reconnects"
                );
                rt_state.device_error.store(true, Ordering::Release);
                Ok(Self::open_headless(rt_state, recovered_tap))
            }
        }
    }

    fn open_headless(rt_state: Arc<SharedRtState>, mut tap_tx: Producer<f32>) -> Self {
        let sample_rate = 48_000u32;
        let channels = 2usize;
        rt_state.sample_rate.store(sample_rate, Ordering::Release);
        let capacity = (sample_rate as usize) * channels / 2;
        let (producer, mut consumer) = RingBuffer::<f32>::new(capacity);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        // Consume ~10ms chunks at real-time pace (480 frames @ 48 kHz = 10ms)
        let join = std::thread::Builder::new()
            .name("dore-audio-headless".to_owned())
            .spawn(move || {
                let frames_per_tick = 480usize;
                while !stop_bg.load(Ordering::Acquire) {
                    if rt_state.flush_requested.swap(false, Ordering::AcqRel) {
                        while consumer.pop().is_ok() {}
                    }
                    if rt_state.playing.load(Ordering::Acquire) {
                        let mut frames_popped = 0u64;
                        for _ in 0..frames_per_tick {
                            let l = consumer.pop();
                            let r = consumer.pop();
                            if let (Ok(sl), Ok(sr)) = (l, r) {
                                let _ = tap_tx.push((sl + sr) * 0.5);
                                frames_popped = frames_popped.saturating_add(1);
                            } else {
                                rt_state.underrun.store(true, Ordering::Release);
                                break;
                            }
                        }
                        if frames_popped > 0 {
                            rt_state.underrun.store(false, Ordering::Release);
                            rt_state
                                .played_frames
                                .fetch_add(frames_popped, Ordering::Relaxed);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
            .ok();

        Self {
            backend: OutputBackend::Headless { stop, join },
            producer,
            sample_rate,
            channels,
        }
    }

    fn open_cpal(
        rt_state: Arc<SharedRtState>,
        mut tap_tx: Producer<f32>,
    ) -> Result<Self, (AudioError, Producer<f32>)> {
        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            return Err((
                AudioError::OutputDevice("устройство вывода звука не найдено".to_owned()),
                tap_tx,
            ));
        };
        let device_name = device.to_string();
        let supported = match device.default_output_config() {
            Ok(c) => c,
            Err(err) => return Err((AudioError::OutputDevice(err.to_string()), tap_tx)),
        };

        let sample_rate = supported.sample_rate();
        let channels = usize::from(supported.channels().max(1));
        let sample_format = supported.sample_format();
        let stream_config: StreamConfig = supported.into();
        rt_state.sample_rate.store(sample_rate, Ordering::Release);

        // ~0.45s lock-free ring buffer between decoder thread and real-time audio callback
        let ring_capacity = ((sample_rate as usize) * channels * 9 / 20).max(16_384);
        let (producer, mut consumer) = RingBuffer::<f32>::new(ring_capacity);

        let rt_err = Arc::clone(&rt_state);
        let err_fn = move |_err| {
            // Strictly zero allocations / zero blocking in error callback
            rt_err.device_error.store(true, Ordering::Release);
        };

        let rt_cb = Arc::clone(&rt_state);
        let stream_res = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                stream_config,
                move |data: &mut [f32], _| {
                    // REAL-TIME AUDIO CALLBACK: ZERO allocations, ZERO locks, ZERO logging!
                    if rt_cb.flush_requested.swap(false, Ordering::AcqRel) {
                        while consumer.pop().is_ok() {}
                    }
                    if !rt_cb.playing.load(Ordering::Acquire) {
                        for slot in data.iter_mut() {
                            *slot = 0.0;
                        }
                        return;
                    }

                    let mut produced_frames = 0u64;
                    let mut had_underrun = false;
                    for frame in data.chunks_mut(channels) {
                        let mut frame_ok = true;
                        let mut mono_sum = 0.0f32;
                        for slot in frame.iter_mut() {
                            if let Ok(sample) = consumer.pop() {
                                *slot = sample;
                                mono_sum += sample;
                            } else {
                                *slot = 0.0;
                                frame_ok = false;
                                had_underrun = true;
                            }
                        }
                        if frame_ok {
                            produced_frames = produced_frames.saturating_add(1);
                            let _ = tap_tx.push(mono_sum / (channels as f32));
                        }
                    }

                    if produced_frames > 0 {
                        rt_cb
                            .played_frames
                            .fetch_add(produced_frames, Ordering::Relaxed);
                    }
                    rt_cb.underrun.store(had_underrun, Ordering::Release);
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_output_stream(
                stream_config,
                move |data: &mut [i16], _| {
                    if rt_cb.flush_requested.swap(false, Ordering::AcqRel) {
                        while consumer.pop().is_ok() {}
                    }
                    if !rt_cb.playing.load(Ordering::Acquire) {
                        for slot in data.iter_mut() {
                            *slot = 0;
                        }
                        return;
                    }

                    let mut produced_frames = 0u64;
                    let mut had_underrun = false;
                    for frame in data.chunks_mut(channels) {
                        let mut frame_ok = true;
                        let mut mono_sum = 0.0f32;
                        for slot in frame.iter_mut() {
                            if let Ok(sample) = consumer.pop() {
                                let clamped = sample.clamp(-1.0, 1.0);
                                *slot = (clamped * f32::from(i16::MAX)) as i16;
                                mono_sum += clamped;
                            } else {
                                *slot = 0;
                                frame_ok = false;
                                had_underrun = true;
                            }
                        }
                        if frame_ok {
                            produced_frames = produced_frames.saturating_add(1);
                            let _ = tap_tx.push(mono_sum / (channels as f32));
                        }
                    }

                    if produced_frames > 0 {
                        rt_cb
                            .played_frames
                            .fetch_add(produced_frames, Ordering::Relaxed);
                    }
                    rt_cb.underrun.store(had_underrun, Ordering::Release);
                },
                err_fn,
                None,
            ),
            SampleFormat::U16 => device.build_output_stream(
                stream_config,
                move |data: &mut [u16], _| {
                    if rt_cb.flush_requested.swap(false, Ordering::AcqRel) {
                        while consumer.pop().is_ok() {}
                    }
                    if !rt_cb.playing.load(Ordering::Acquire) {
                        for slot in data.iter_mut() {
                            *slot = u16::MAX / 2;
                        }
                        return;
                    }

                    let mut produced_frames = 0u64;
                    let mut had_underrun = false;
                    for frame in data.chunks_mut(channels) {
                        let mut frame_ok = true;
                        let mut mono_sum = 0.0f32;
                        for slot in frame.iter_mut() {
                            if let Ok(sample) = consumer.pop() {
                                let clamped = sample.clamp(-1.0, 1.0);
                                *slot = (((clamped + 1.0) * 0.5) * f32::from(u16::MAX)) as u16;
                                mono_sum += clamped;
                            } else {
                                *slot = u16::MAX / 2;
                                frame_ok = false;
                                had_underrun = true;
                            }
                        }
                        if frame_ok {
                            produced_frames = produced_frames.saturating_add(1);
                            let _ = tap_tx.push(mono_sum / (channels as f32));
                        }
                    }

                    if produced_frames > 0 {
                        rt_cb
                            .played_frames
                            .fetch_add(produced_frames, Ordering::Relaxed);
                    }
                    rt_cb.underrun.store(had_underrun, Ordering::Release);
                },
                err_fn,
                None,
            ),
            other => {
                return Err((
                    AudioError::OutputDevice(format!(
                        "неподдерживаемый формат сэмплов: {other:?}"
                    )),
                    tap_tx,
                ));
            }
        };

        let stream = match stream_res {
            Ok(s) => s,
            Err(err) => {
                // `tap_tx` was moved into closure; recreate a fresh tap pair for fallback caller
                let (fresh_tx, _) = RingBuffer::<f32>::new(16_384);
                return Err((AudioError::OutputDevice(err.to_string()), fresh_tx));
            }
        };

        if let Err(err) = stream.play() {
            let (fresh_tx, _) = RingBuffer::<f32>::new(16_384);
            return Err((AudioError::OutputDevice(err.to_string()), fresh_tx));
        }

        rt_state.device_error.store(false, Ordering::Release);
        tracing::info!(
            device = %device_name,
            sample_rate,
            channels,
            "cpal audio output stream started"
        );

        Ok(Self {
            backend: OutputBackend::Cpal {
                _stream: stream,
                device_name,
            },
            producer,
            sample_rate,
            channels,
        })
    }

    fn device_name(&self) -> Option<&str> {
        match &self.backend {
            OutputBackend::Cpal { device_name, .. } => Some(device_name.as_str()),
            OutputBackend::Headless { .. } => None,
        }
    }
}

// ============================================================================
// Analyzer Thread (60 Hz FFT over actually-output samples)
// ============================================================================

fn run_analyzer_thread(
    stop: Arc<AtomicBool>,
    window_visible: Arc<AtomicBool>,
    rt_state: Arc<SharedRtState>,
    tap_rx_holder: Arc<Mutex<Option<Consumer<f32>>>>,
    spectrum_tx: watch::Sender<SpectrumSnapshot>,
) {
    let mut analyzer = SpectrumAnalyzer::new(rt_state.sample_rate.load(Ordering::Acquire));
    let mut active_rx: Option<Consumer<f32>> = tap_rx_holder
        .lock()
        .ok()
        .and_then(|mut g| g.take());
    let mut sent_idle = true;

    while !stop.load(Ordering::Acquire) {
        // Check if output reopen installed a fresh tap consumer
        if let Ok(mut guard) = tap_rx_holder.try_lock()
            && let Some(fresh_rx) = guard.take()
        {
            active_rx = Some(fresh_rx);
            analyzer.set_sample_rate(rt_state.sample_rate.load(Ordering::Acquire));
        }

        let visible = window_visible.load(Ordering::Acquire);
        let playing = rt_state.playing.load(Ordering::Acquire);

        if !visible {
            // Drain tap cheaply without running FFT while window is minimized/hidden
            if let Some(rx) = &mut active_rx {
                while rx.pop().is_ok() {}
            }
            if !sent_idle {
                let _ = spectrum_tx.send(SpectrumSnapshot::default());
                sent_idle = true;
            }
            std::thread::sleep(Duration::from_millis(60));
            continue;
        }

        if !playing && sent_idle {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }

        let mut popped_any = false;
        if let Some(rx) = &mut active_rx {
            while let Ok(sample) = rx.pop() {
                analyzer.push_mono(sample);
                popped_any = true;
            }
        }

        if playing && popped_any {
            let snap = analyzer.compute_frame();
            let _ = spectrum_tx.send(snap);
            sent_idle = false;
        } else if !sent_idle {
            let decayed = analyzer.decay_to_idle();
            let is_still_active = decayed.is_active;
            let _ = spectrum_tx.send(decayed);
            if !is_still_active {
                sent_idle = true;
            }
        }

        std::thread::sleep(ANALYZER_PERIOD);
    }
}

// ============================================================================
// Engine Decoder / Mixer / Watchdog Worker
// ============================================================================

struct PendingTransition {
    finished_uri: TrackUri,
    listened_ms: u64,
    measured_lufs: Option<f32>,
    next_uri: Option<TrackUri>,
    trigger_at_output_frame: u64,
}

struct CrossfadeProgress {
    frames_mixed: u64,
    total_fade_frames: u64,
}

struct AudioEngineWorker {
    config: AudioEngineConfig,
    net: NetClient,
    runtime: Handle,
    store: ChunkStore,
    re_resolver: Arc<dyn StreamReResolver>,
    self_cmd_tx: mpsc::Sender<EngineCommand>,
    event_tx: tokio_mpsc::UnboundedSender<AudioEvent>,
    telemetry_tx: watch::Sender<PlaybackTelemetry>,
    rt_state: Arc<SharedRtState>,
    abort_wait_seq: Arc<AtomicU64>,
    tap_rx_slot: Arc<Mutex<Option<Consumer<f32>>>>,
    output: Option<ActiveOutput>,

    active_deck: Option<OpenedDeck>,
    next_deck: Option<OpenedDeck>,
    crossfade: Option<CrossfadeProgress>,
    pending_transition: Option<PendingTransition>,

    load_generation: u64,
    next_generation: u64,
    /// Anchor output frame counter matching `active_deck.base_position_ms`.
    deck_start_output_frame: u64,
    /// Total frames pushed into the current output stream's `rtrb`.
    total_pushed_frames: u64,
    /// True after `flush_output_ring` until the audio thread drains `rtrb`.
    awaiting_flush: bool,

    volume: f32,
    muted: bool,
    normalization_enabled: bool,
    crossfade_ms: u32,
    equalizer: GraphicEqualizer,
    gain_stage: GainAndLimiter,

    raw_pcm_a: Vec<f32>,
    raw_pcm_b: Vec<f32>,
    mix_buf: Vec<f32>,

    last_buffering_reported: Arc<AtomicBool>,
    last_published_telemetry: Option<PlaybackTelemetry>,
    last_telemetry_at: Instant,
    last_device_poll_at: Instant,
    last_device_reopen_at: Instant,
    output_degraded_to_headless: bool,
    watchdog_last_frame: u64,
    watchdog_last_advance: Instant,
}

impl AudioEngineWorker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: AudioEngineConfig,
        net: NetClient,
        runtime: Handle,
        store: ChunkStore,
        re_resolver: Arc<dyn StreamReResolver>,
        self_cmd_tx: mpsc::Sender<EngineCommand>,
        event_tx: tokio_mpsc::UnboundedSender<AudioEvent>,
        telemetry_tx: watch::Sender<PlaybackTelemetry>,
        rt_state: Arc<SharedRtState>,
        abort_wait_seq: Arc<AtomicU64>,
        initial_tap_tx: Producer<f32>,
        tap_rx_slot: Arc<Mutex<Option<Consumer<f32>>>>,
    ) -> Self {
        let output = ActiveOutput::open(config.headless, Arc::clone(&rt_state), initial_tap_tx).ok();
        let output_degraded_to_headless =
            !config.headless && output.as_ref().is_some_and(|o| o.device_name().is_none());
        let out_rate = output.as_ref().map_or(48_000, |o| o.sample_rate);
        let out_ch = output.as_ref().map_or(2, |o| o.channels);
        let volume = config.initial_volume.clamp(0.0, 1.0);
        let normalization_enabled = config.normalization_enabled;
        let crossfade_ms = config.crossfade_ms;
        let equalizer = GraphicEqualizer::new(out_rate, out_ch, config.equalizer.clone());

        Self {
            config,
            net,
            runtime,
            store,
            re_resolver,
            self_cmd_tx,
            event_tx,
            telemetry_tx,
            rt_state,
            abort_wait_seq,
            tap_rx_slot,
            output,
            active_deck: None,
            next_deck: None,
            crossfade: None,
            pending_transition: None,
            load_generation: 0,
            next_generation: 0,
            deck_start_output_frame: 0,
            total_pushed_frames: 0,
            awaiting_flush: false,
            volume,
            muted: false,
            normalization_enabled,
            crossfade_ms,
            equalizer,
            gain_stage: GainAndLimiter::new(volume, out_rate),
            raw_pcm_a: Vec::with_capacity(8192),
            raw_pcm_b: Vec::with_capacity(8192),
            mix_buf: Vec::with_capacity(8192),
            last_buffering_reported: Arc::new(AtomicBool::new(false)),
            last_published_telemetry: None,
            last_telemetry_at: Instant::now(),
            last_device_poll_at: Instant::now(),
            last_device_reopen_at: Instant::now(),
            output_degraded_to_headless,
            watchdog_last_frame: 0,
            watchdog_last_advance: Instant::now(),
        }
    }

    fn run(&mut self, cmd_rx: mpsc::Receiver<EngineCommand>) {
        loop {
            // Drain all pending control commands without blocking
            loop {
                match cmd_rx.try_recv() {
                    Ok(EngineCommand::Shutdown) => {
                        self.unload_all();
                        return;
                    }
                    Ok(cmd) => self.handle_command(cmd),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.unload_all();
                        return;
                    }
                }
            }

            // Pump audio samples if playing & deck active
            let did_work = self.pump_audio();

            // Check delayed EOF / gapless transition completion based on DAC-output frames
            self.check_pending_transition();

            // Check output device error / hot-swap and 10s stall watchdog
            self.check_device_and_watchdog();

            // Publish ~12 Hz output-accurate telemetry (deduplicated when unchanged/idle)
            if self.last_telemetry_at.elapsed() >= TELEMETRY_PERIOD {
                self.publish_telemetry();
                self.last_telemetry_at = Instant::now();
            }

            if !did_work {
                // Sleep much longer when idle/paused to keep idle CPU near 0% while remaining
                // instantaneously responsive to incoming commands via `cmd_rx`.
                let wait_dur = if self.rt_state.playing.load(Ordering::Acquire) {
                    Duration::from_millis(8)
                } else {
                    Duration::from_millis(120)
                };
                match cmd_rx.recv_timeout(wait_dur) {
                    Ok(EngineCommand::Shutdown) => {
                        self.unload_all();
                        return;
                    }
                    Ok(cmd) => self.handle_command(cmd),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        self.unload_all();
                        return;
                    }
                }
            }
        }
    }

    fn handle_command(&mut self, cmd: EngineCommand) {
        match cmd {
            EngineCommand::LoadAndPlay {
                request,
                start_paused,
                start_position,
            } => {
                self.load_generation = self.load_generation.saturating_add(1);
                self.next_generation = self.next_generation.saturating_add(1);
                let generation = self.load_generation;

                // Stop old playback immediately and flush stale ring buffer samples
                self.rt_state.playing.store(false, Ordering::Release);
                self.flush_output_ring();
                if let Some(mut old) = self.active_deck.take() {
                    old.close();
                }
                if let Some(mut old_next) = self.next_deck.take() {
                    old_next.close();
                }
                self.crossfade = None;
                self.pending_transition = None;
                self.report_buffering(true);

                self.spawn_deck_opener(request, generation, false, start_paused, start_position);
            }
            EngineCommand::PrepareNext { request } => {
                self.next_generation = self.next_generation.saturating_add(1);
                let generation = self.next_generation;
                if let Some(mut old_next) = self.next_deck.take() {
                    old_next.close();
                }
                self.spawn_deck_opener(request, generation, true, false, Duration::ZERO);
            }
            EngineCommand::ClearPreparedNext => {
                self.next_generation = self.next_generation.saturating_add(1);
                if let Some(mut old_next) = self.next_deck.take() {
                    old_next.close();
                }
                self.crossfade = None;
            }
            EngineCommand::Play => {
                if self.active_deck.is_some() {
                    self.rt_state.playing.store(true, Ordering::Release);
                    self.reset_watchdog();
                    self.publish_telemetry();
                }
            }
            EngineCommand::Pause => {
                self.rt_state.playing.store(false, Ordering::Release);
                self.publish_telemetry();
            }
            EngineCommand::Stop => {
                self.unload_all();
                self.publish_telemetry();
            }
            EngineCommand::Seek(target) => {
                self.handle_seek(target);
            }
            EngineCommand::SetVolume(vol) => {
                self.volume = vol.clamp(0.0, 1.0);
                self.refresh_target_gain();
            }
            EngineCommand::SetMuted(muted) => {
                self.muted = muted;
                self.refresh_target_gain();
            }
            EngineCommand::SetNormalization(enabled) => {
                self.normalization_enabled = enabled;
                self.refresh_target_gain();
            }
            EngineCommand::SetCrossfadeMs(ms) => {
                self.crossfade_ms = ms;
            }
            EngineCommand::SetEqualizer(params) => {
                self.equalizer.set_params(params);
            }
            EngineCommand::SetCacheLimitBytes(limit) => {
                self.store.set_disk_limit_bytes(limit);
                let _ = self.event_tx.send(AudioEvent::CacheUsageChanged {
                    used_bytes: self.store.disk_used_bytes(),
                });
            }
            EngineCommand::ClearCache => {
                self.store.clear_all();
                let _ = self.event_tx.send(AudioEvent::CacheUsageChanged {
                    used_bytes: self.store.disk_used_bytes(),
                });
            }
            EngineCommand::UpdateNetClient(next_net) => {
                self.net = next_net.clone();
                if let Some(deck) = &mut self.active_deck {
                    deck.update_net(next_net.clone());
                }
                if let Some(next_deck) = &mut self.next_deck {
                    next_deck.update_net(next_net);
                }
            }
            EngineCommand::WakePrefetch => {
                if let Some(deck) = &self.active_deck {
                    deck.wake_prefetch();
                }
            }
            EngineCommand::ReopenOutputDevice => {
                self.reopen_output_device_at_current_position(false);
            }
            EngineCommand::InternalDeckOpened {
                generation,
                is_next,
                start_paused,
                start_position,
                result,
            } => {
                let result = *result;
                if is_next {
                    if generation != self.next_generation {
                        if let Ok(mut deck) = result {
                            deck.close();
                        }
                        return;
                    }
                    match result {
                        Ok(deck) => {
                            tracing::debug!(track = %deck.track_uri, "preloaded next track ready for gapless/crossfade");
                            self.next_deck = Some(deck);
                        }
                        Err((uri, err)) => {
                            tracing::warn!(track = %uri, error = %err, "failed preloading next track");
                        }
                    }
                } else {
                    if generation != self.load_generation {
                        if let Ok(mut deck) = result {
                            deck.close();
                        }
                        return;
                    }
                    self.report_buffering(false);
                    match result {
                        Ok(mut deck) => {
                            if start_position > Duration::ZERO
                                && let Err(err) = deck.seek(start_position)
                            {
                                tracing::warn!(
                                    track = %deck.track_uri,
                                    error = %err,
                                    "initial start_position seek failed; starting at 0"
                                );
                            }
                            let info = deck.info.clone();
                            let duration_ms = deck.duration_ms;
                            let uri = deck.track_uri.clone();

                            self.flush_output_ring();
                            self.deck_start_output_frame =
                                self.rt_state.played_frames.load(Ordering::Acquire);
                            self.total_pushed_frames = self.deck_start_output_frame;
                            self.active_deck = Some(deck);
                            self.crossfade = None;
                            self.pending_transition = None;
                            self.refresh_target_gain();
                            self.rt_state.playing.store(!start_paused, Ordering::Release);
                            self.reset_watchdog();

                            let _ = self.event_tx.send(AudioEvent::TrackLoaded {
                                track_uri: uri,
                                info,
                                duration_ms,
                            });
                            self.publish_telemetry();
                        }
                        Err((uri, err)) => {
                            self.rt_state.playing.store(false, Ordering::Release);
                            let _ = self.event_tx.send(AudioEvent::TrackError {
                                track_uri: uri,
                                error: err,
                            });
                            self.publish_telemetry();
                        }
                    }
                }
            }
            EngineCommand::Shutdown => {}
        }
    }

    fn spawn_deck_opener(
        &self,
        request: TrackLoadRequest,
        generation: u64,
        is_next: bool,
        start_paused: bool,
        start_position: Duration,
    ) {
        let net = self.net.clone();
        let rt_handle = self.runtime.clone();
        let store = self.store.clone();
        let resolver = Arc::clone(&self.re_resolver);
        let reply_tx = self.self_cmd_tx.clone();
        let track_uri = request.track_uri.clone();

        let abort_seq_arc = Arc::clone(&self.abort_wait_seq);
        let captured_abort_seq = abort_seq_arc.load(Ordering::Acquire);
        let on_buffering = if is_next {
            None
        } else {
            let ev_tx = self.event_tx.clone();
            let flag = Arc::clone(&self.last_buffering_reported);
            Some(Arc::new(move |waiting: bool| {
                let prev = flag.swap(waiting, Ordering::AcqRel);
                if prev != waiting {
                    let _ = ev_tx.send(AudioEvent::BufferingChanged(waiting));
                }
            }) as Arc<dyn Fn(bool) + Send + Sync>)
        };

        let hooks = StreamRuntimeHooks {
            chunk_wait_timeout: self.config.chunk_wait_timeout,
            on_buffering,
            should_abort: Some(Arc::new(move || {
                abort_seq_arc.load(Ordering::Acquire) != captured_abort_seq
            })),
        };

        self.runtime.spawn_blocking(move || {
            let res = OpenedDeck::open(request, &net, &rt_handle, &store, &resolver, hooks)
                .map_err(|err| (track_uri, err.to_string()));
            let _ = reply_tx.send(EngineCommand::InternalDeckOpened {
                generation,
                is_next,
                start_paused,
                start_position,
                result: Box::new(res),
            });
        });
    }

    fn handle_seek(&mut self, target: Duration) {
        if self.active_deck.is_none() {
            return;
        }
        let was_playing = self.rt_state.playing.load(Ordering::Acquire);
        self.rt_state.playing.store(false, Ordering::Release);
        self.flush_output_ring();
        self.crossfade = None;
        self.pending_transition = None;

        let seek_res = self.active_deck.as_mut().map(|deck| {
            let uri = deck.track_uri.clone();
            (uri, deck.seek(target))
        });

        match seek_res {
            Some((_, Ok(_))) => {
                self.equalizer.reset();
                self.deck_start_output_frame = self.rt_state.played_frames.load(Ordering::Acquire);
                self.total_pushed_frames = self.deck_start_output_frame;
                self.rt_state.playing.store(was_playing, Ordering::Release);
                self.reset_watchdog();
                self.publish_telemetry();
            }
            Some((uri, Err(err))) => {
                tracing::warn!(track = %uri, error = %err, "seek failed");
                self.rt_state.playing.store(was_playing, Ordering::Release);
            }
            None => {}
        }
    }

    fn pump_audio(&mut self) -> bool {
        if !self.rt_state.playing.load(Ordering::Acquire) {
            return false;
        }
        let Some(out) = &mut self.output else {
            return false;
        };
        if self.active_deck.is_none() {
            return false;
        }
        if self.awaiting_flush {
            if self.rt_state.flush_requested.load(Ordering::Acquire) {
                return false;
            }
            let now_played = self.rt_state.played_frames.load(Ordering::Acquire);
            self.deck_start_output_frame = now_played;
            self.total_pushed_frames = now_played;
            self.awaiting_flush = false;
        }

        let free_slots = out.producer.slots();
        let out_ch = out.channels.max(1);
        let out_rate = out.sample_rate.max(8_000);
        // Only pump when there's room for at least 256 frames to keep batches efficient
        if free_slots < 256 * out_ch {
            return false;
        }

        // Check whether to initiate crossfade into pre-prepared `next_deck`
        if self.crossfade.is_none()
            && self.crossfade_ms > 0
            && self.next_deck.is_some()
            && let Some(deck_a) = &self.active_deck
            && deck_a.duration_ms > u64::from(self.crossfade_ms) + 1_000
        {
            let pushed_pos_ms = deck_a.base_position_ms.saturating_add(
                deck_a
                    .pushed_frames
                    .saturating_mul(1_000)
                    / u64::from(out_rate),
            );
            let remaining_ms = deck_a.duration_ms.saturating_sub(pushed_pos_ms);
            if remaining_ms <= u64::from(self.crossfade_ms) {
                let fade_frames = (u64::from(self.crossfade_ms) * u64::from(out_rate) / 1_000).max(1);
                self.crossfade = Some(CrossfadeProgress {
                    frames_mixed: 0,
                    total_fade_frames: fade_frames,
                });
            }
        }

        // Handle active equal-power crossfade mixing between `active_deck` and `next_deck`
        if let Some(mut cf) = self.crossfade.take() {
            let mixed = self.pump_crossfade_slice(&mut cf, out_rate, out_ch, free_slots);
            match mixed {
                Ok(true) => {
                    // Crossfade still ongoing
                    self.crossfade = Some(cf);
                    return true;
                }
                Ok(false) => {
                    // Crossfade finished -> promote next_deck!
                    self.promote_next_deck_after_crossfade();
                    return true;
                }
                Err(err) => {
                    if let Some(deck) = &self.active_deck {
                        let _ = self.event_tx.send(AudioEvent::TrackError {
                            track_uri: deck.track_uri.clone(),
                            error: err.to_string(),
                        });
                    }
                    self.rt_state.playing.store(false, Ordering::Release);
                    return false;
                }
            }
        }

        // Standard single-deck decoding -> DSP -> rtrb push
        let Some(deck) = &mut self.active_deck else {
            return false;
        };

        if deck.eof && deck.staging_cursor >= deck.staging_pcm.len() {
            // Deck A reached EOF!
            if self.next_deck.is_some() {
                self.promote_next_deck_gapless();
                return true;
            }
            if self.pending_transition.is_none() {
                let transition_frame = self.total_pushed_frames;
                self.pending_transition = Some(PendingTransition {
                    finished_uri: deck.track_uri.clone(),
                    listened_ms: deck.listened_ms,
                    measured_lufs: deck.loudness_meter.estimated_lufs(),
                    next_uri: None,
                    trigger_at_output_frame: transition_frame,
                });
            }
            return false;
        }

        match deck.fill_staging(out_rate, out_ch, &mut self.raw_pcm_a) {
            Ok(true) => {
                let available = deck.staging_pcm.len().saturating_sub(deck.staging_cursor);
                let to_take = available.min(free_slots - (free_slots % out_ch));
                if to_take == 0 {
                    return false;
                }

                self.mix_buf.clear();
                if let Some(slice) = deck
                    .staging_pcm
                    .get(deck.staging_cursor..deck.staging_cursor + to_take)
                {
                    self.mix_buf.extend_from_slice(slice);
                }
                deck.staging_cursor = deck.staging_cursor.saturating_add(to_take);

                self.equalizer.configure_format(out_rate, out_ch);
                self.equalizer.process_in_place(&mut self.mix_buf, out_ch);
                self.gain_stage
                    .process_in_place(&mut self.mix_buf, out_ch);

                let pushed = push_interleaved_to_rtrb(out, &self.mix_buf);
                let pushed_frames = (pushed / out_ch) as u64;
                deck.pushed_frames = deck.pushed_frames.saturating_add(pushed_frames);
                deck.listened_ms = deck
                    .listened_ms
                    .saturating_add(pushed_frames.saturating_mul(1_000) / u64::from(out_rate));
                self.total_pushed_frames = self.total_pushed_frames.saturating_add(pushed_frames);
                true
            }
            Ok(false) => {
                // If playback was aborted externally (Stop / LoadAndPlay during an offline wait),
                // return immediately so the queued control command takes effect cleanly.
                if !self.rt_state.playing.load(Ordering::Acquire) {
                    return false;
                }
                // Reached EOF cleanly
                if self.next_deck.is_some() {
                    self.promote_next_deck_gapless();
                    return true;
                }
                if self.pending_transition.is_none() {
                    let transition_frame = self.total_pushed_frames;
                    self.pending_transition = Some(PendingTransition {
                        finished_uri: deck.track_uri.clone(),
                        listened_ms: deck.listened_ms,
                        measured_lufs: deck.loudness_meter.estimated_lufs(),
                        next_uri: None,
                        trigger_at_output_frame: transition_frame,
                    });
                }
                false
            }
            Err(err) => {
                let uri = deck.track_uri.clone();
                self.rt_state.playing.store(false, Ordering::Release);
                let _ = self.event_tx.send(AudioEvent::TrackError {
                    track_uri: uri,
                    error: err.to_string(),
                });
                false
            }
        }
    }

    fn pump_crossfade_slice(
        &mut self,
        cf: &mut CrossfadeProgress,
        out_rate: u32,
        out_ch: usize,
        free_slots: usize,
    ) -> Result<bool, AudioError> {
        let (Some(deck_a), Some(deck_b), Some(out)) =
            (&mut self.active_deck, &mut self.next_deck, &mut self.output)
        else {
            return Ok(false);
        };

        let a_ok = deck_a.fill_staging(out_rate, out_ch, &mut self.raw_pcm_a)?;
        let b_ok = deck_b.fill_staging(out_rate, out_ch, &mut self.raw_pcm_b)?;
        if !a_ok || !b_ok {
            return Ok(false);
        }

        let avail_a = (deck_a.staging_pcm.len() - deck_a.staging_cursor) / out_ch;
        let avail_b = (deck_b.staging_pcm.len() - deck_b.staging_cursor) / out_ch;
        let max_frames = (free_slots / out_ch).min(avail_a).min(avail_b);
        let rem_fade = usize::try_from(
            cf.total_fade_frames
                .saturating_sub(cf.frames_mixed)
                .min(u64::from(u32::MAX)),
        )
        .unwrap_or(usize::MAX);
        let mix_frames = max_frames.min(rem_fade);

        if mix_frames == 0 {
            return Ok(cf.frames_mixed < cf.total_fade_frames);
        }

        let norm_a = compute_normalization_gain(deck_a.loudness, self.normalization_enabled);
        let norm_b = compute_normalization_gain(deck_b.loudness, self.normalization_enabled);
        let user_vol = if self.muted { 0.0 } else { self.volume };

        self.mix_buf.clear();
        self.mix_buf.reserve(mix_frames.saturating_mul(out_ch));

        for f in 0..mix_frames {
            let progress = ((cf.frames_mixed.saturating_add(f as u64)) as f32)
                / (cf.total_fade_frames.max(1) as f32);
            let angle = progress.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2;
            let gain_a = angle.cos() * norm_a * user_vol;
            let gain_b = angle.sin() * norm_b * user_vol;

            for ch in 0..out_ch {
                let idx_a = deck_a.staging_cursor + f * out_ch + ch;
                let idx_b = deck_b.staging_cursor + f * out_ch + ch;
                let sa = deck_a.staging_pcm.get(idx_a).copied().unwrap_or(0.0);
                let sb = deck_b.staging_pcm.get(idx_b).copied().unwrap_or(0.0);
                self.mix_buf.push(sa * gain_a + sb * gain_b);
            }
        }

        self.equalizer.configure_format(out_rate, out_ch);
        self.equalizer.process_in_place(&mut self.mix_buf, out_ch);
        for s in &mut self.mix_buf {
            *s = crate::dsp::soft_limit_sample(*s);
        }

        let samples_consumed = mix_frames.saturating_mul(out_ch);
        deck_a.staging_cursor = deck_a.staging_cursor.saturating_add(samples_consumed);
        deck_b.staging_cursor = deck_b.staging_cursor.saturating_add(samples_consumed);

        let pushed = push_interleaved_to_rtrb(out, &self.mix_buf);
        let pushed_frames = (pushed / out_ch) as u64;
        deck_a.pushed_frames = deck_a.pushed_frames.saturating_add(pushed_frames);
        deck_b.pushed_frames = deck_b.pushed_frames.saturating_add(pushed_frames);
        let dt_ms = pushed_frames.saturating_mul(1_000) / u64::from(out_rate);
        deck_a.listened_ms = deck_a.listened_ms.saturating_add(dt_ms);
        deck_b.listened_ms = deck_b.listened_ms.saturating_add(dt_ms);
        self.total_pushed_frames = self.total_pushed_frames.saturating_add(pushed_frames);
        cf.frames_mixed = cf.frames_mixed.saturating_add(pushed_frames);

        Ok(cf.frames_mixed < cf.total_fade_frames)
    }

    fn promote_next_deck_gapless(&mut self) {
        let Some(mut finished) = self.active_deck.take() else {
            return;
        };
        let Some(next) = self.next_deck.take() else {
            self.active_deck = Some(finished);
            return;
        };

        let swap_frame = self.total_pushed_frames;
        let next_uri = next.track_uri.clone();
        let next_info = next.info.clone();
        let next_dur = next.duration_ms;

        finished.close();
        self.pending_transition = Some(PendingTransition {
            finished_uri: finished.track_uri,
            listened_ms: finished.listened_ms,
            measured_lufs: finished.loudness_meter.estimated_lufs(),
            next_uri: Some(next_uri.clone()),
            trigger_at_output_frame: swap_frame,
        });

        self.active_deck = Some(next);
        self.deck_start_output_frame = swap_frame;
        self.refresh_target_gain();

        let _ = self.event_tx.send(AudioEvent::TrackLoaded {
            track_uri: next_uri,
            info: next_info,
            duration_ms: next_dur,
        });
    }

    fn promote_next_deck_after_crossfade(&mut self) {
        let Some(mut finished) = self.active_deck.take() else {
            return;
        };
        let Some(next) = self.next_deck.take() else {
            self.active_deck = Some(finished);
            return;
        };

        let out_rate = self.output.as_ref().map_or(48_000, |o| o.sample_rate);
        let next_already_ms = next.pushed_frames.saturating_mul(1_000) / u64::from(out_rate);
        let next_uri = next.track_uri.clone();
        let next_info = next.info.clone();
        let next_dur = next.duration_ms;

        let finished_uri = finished.track_uri.clone();
        let listened_ms = finished.listened_ms;
        let measured_lufs = finished.loudness_meter.estimated_lufs();
        finished.close();

        let mut promoted = next;
        promoted.base_position_ms = next_already_ms;
        promoted.pushed_frames = 0;

        self.active_deck = Some(promoted);
        self.deck_start_output_frame = self.rt_state.played_frames.load(Ordering::Acquire);
        self.refresh_target_gain();

        let _ = self.event_tx.send(AudioEvent::TrackFinished {
            track_uri: finished_uri,
            listened_ms,
            measured_lufs,
            transitioned_to_next: Some(next_uri.clone()),
        });
        let _ = self.event_tx.send(AudioEvent::TrackLoaded {
            track_uri: next_uri,
            info: next_info,
            duration_ms: next_dur,
        });
    }

    fn check_pending_transition(&mut self) {
        let played = self.rt_state.played_frames.load(Ordering::Acquire);
        let should_fire = self
            .pending_transition
            .as_ref()
            .is_some_and(|p| played >= p.trigger_at_output_frame);

        if should_fire && let Some(done) = self.pending_transition.take() {
            if done.next_uri.is_none() {
                self.rt_state.playing.store(false, Ordering::Release);
            }
            let _ = self.event_tx.send(AudioEvent::TrackFinished {
                track_uri: done.finished_uri,
                listened_ms: done.listened_ms,
                measured_lufs: done.measured_lufs,
                transitioned_to_next: done.next_uri,
            });
            self.publish_telemetry();
        }
    }

    fn check_device_and_watchdog(&mut self) {
        let playing = self.rt_state.playing.load(Ordering::Acquire);
        let buffering = self.current_is_buffering();
        self.report_buffering(buffering);

        // 1. Detect output device error or OS default device change (headphones unplugged/plugged).
        // Rate-limit recovery retries when no hardware device is available so unplugging all audio
        // hardware never causes a tight CPU spin loop!
        let device_errored = self.rt_state.device_error.load(Ordering::Acquire);
        let mut should_reopen = false;

        if !self.config.headless && self.last_device_poll_at.elapsed() >= DEVICE_POLL_INTERVAL {
            self.last_device_poll_at = Instant::now();
            let current_default = cpal::default_host()
                .default_output_device()
                .map(|d| d.to_string());
            let active_name = self.output.as_ref().and_then(ActiveOutput::device_name);

            if current_default.is_some() && current_default.as_deref() != active_name {
                // New or reconnected hardware device detected (or switching back from headless fallback)
                should_reopen = true;
            } else if device_errored
                && current_default.is_some()
                && self.last_device_reopen_at.elapsed() >= DEVICE_POLL_INTERVAL
            {
                should_reopen = true;
            } else if device_errored
                && current_default.is_none()
                && !self.output_degraded_to_headless
            {
                // All hardware devices disappeared (e.g. only headphones unplugged); degrade cleanly once.
                should_reopen = true;
            }
        } else if device_errored
            && !self.output_degraded_to_headless
            && self.last_device_reopen_at.elapsed() >= DEVICE_POLL_INTERVAL
        {
            should_reopen = true;
        }

        if should_reopen {
            self.reopen_output_device_at_current_position(false);
            return;
        }

        // 2. Playback stall watchdog (>10s without advancing while playing & not legitimately buffering)
        if playing && self.active_deck.is_some() && !buffering {
            let now_frame = self.rt_state.played_frames.load(Ordering::Acquire);
            if now_frame > self.watchdog_last_frame {
                self.watchdog_last_frame = now_frame;
                self.watchdog_last_advance = Instant::now();
            } else if self.watchdog_last_advance.elapsed() >= self.config.watchdog_timeout {
                tracing::warn!(
                    timeout_secs = self.config.watchdog_timeout.as_secs(),
                    "audio playback watchdog triggered; restarting output pipeline"
                );
                self.reopen_output_device_at_current_position(true);
            }
        } else {
            self.reset_watchdog();
        }
    }

    fn reopen_output_device_at_current_position(&mut self, triggered_by_watchdog: bool) {
        self.last_device_reopen_at = Instant::now();
        let resume_pos_ms = self.current_position_ms();
        let was_playing = self.rt_state.playing.load(Ordering::Acquire);
        let was_degraded = self.output_degraded_to_headless;

        self.rt_state.playing.store(false, Ordering::Release);
        // Drop old stream cleanly before opening the new device
        self.output = None;

        let (tap_tx, tap_rx) = RingBuffer::<f32>::new(16_384);
        if let Ok(mut guard) = self.tap_rx_slot.lock() {
            *guard = Some(tap_rx);
        }

        let new_output =
            ActiveOutput::open(self.config.headless, Arc::clone(&self.rt_state), tap_tx).ok();
        let real_device_name = new_output
            .as_ref()
            .and_then(ActiveOutput::device_name)
            .map(str::to_owned);
        let now_degraded = !self.config.headless && real_device_name.is_none();
        self.output_degraded_to_headless = now_degraded;

        let new_name = match real_device_name {
            Some(name) => name,
            None if self.config.headless => "Headless".to_owned(),
            None => "Устройство вывода отключено (ожидание подключения)".to_owned(),
        };
        let new_rate = new_output.as_ref().map_or(48_000, |o| o.sample_rate);
        let new_ch = new_output.as_ref().map_or(2, |o| o.channels);
        self.output = new_output;
        self.equalizer.configure_format(new_rate, new_ch);
        self.equalizer.reset();
        self.rt_state.flush_requested.store(false, Ordering::Release);
        self.awaiting_flush = false;
        self.gain_stage = GainAndLimiter::new(self.effective_target_gain(), new_rate);

        if let Some(deck) = &mut self.active_deck {
            // Re-sync deck resampler and position after device swap
            deck.resampler = None;
            let _ = deck.seek(Duration::from_millis(resume_pos_ms));
            let uri = deck.track_uri.clone();
            self.deck_start_output_frame = self.rt_state.played_frames.load(Ordering::Acquire);
            self.total_pushed_frames = self.deck_start_output_frame;
            self.rt_state.playing.store(was_playing, Ordering::Release);
            self.reset_watchdog();

            if triggered_by_watchdog {
                let _ = self.event_tx.send(AudioEvent::WatchdogTriggered {
                    track_uri: uri,
                    position_ms: resume_pos_ms,
                });
            } else if !now_degraded || !was_degraded {
                let _ = self.event_tx.send(AudioEvent::OutputDeviceChanged {
                    device_name: new_name,
                });
            }
        }
    }

    fn current_position_ms(&self) -> u64 {
        let Some(deck) = &self.active_deck else {
            return 0;
        };
        let out_rate = self.output.as_ref().map_or(48_000, |o| o.sample_rate.max(1));
        let played = self.rt_state.played_frames.load(Ordering::Acquire);
        let delta_frames = played.saturating_sub(self.deck_start_output_frame);
        let pos = deck
            .base_position_ms
            .saturating_add(delta_frames.saturating_mul(1_000) / u64::from(out_rate));
        if deck.duration_ms > 0 {
            pos.min(deck.duration_ms)
        } else {
            pos
        }
    }

    fn current_is_buffering(&self) -> bool {
        let deck_wait = self.active_deck.as_ref().is_some_and(OpenedDeck::is_buffering);
        let rt_underrun = self.rt_state.playing.load(Ordering::Acquire)
            && self.rt_state.underrun.load(Ordering::Acquire)
            && self.active_deck.as_ref().is_some_and(|d| !d.eof);
        deck_wait || rt_underrun
    }

    fn report_buffering(&mut self, buffering: bool) {
        let prev = self.last_buffering_reported.swap(buffering, Ordering::AcqRel);
        if prev != buffering {
            let _ = self.event_tx.send(AudioEvent::BufferingChanged(buffering));
        }
    }

    fn publish_telemetry(&mut self) {
        let (duration_ms, buffered_ratio) = self
            .active_deck
            .as_ref()
            .map_or((0, 0.0), |d| (d.duration_ms, d.buffered_ratio()));
        let telemetry = PlaybackTelemetry {
            position_ms: self.current_position_ms(),
            duration_ms,
            buffered_ratio,
            is_playing: self.rt_state.playing.load(Ordering::Acquire),
            is_buffering: self.last_buffering_reported.load(Ordering::Acquire),
        };
        if self.last_published_telemetry == Some(telemetry) {
            return;
        }
        self.last_published_telemetry = Some(telemetry);
        let _ = self.telemetry_tx.send(telemetry);
    }

    fn effective_target_gain(&self) -> f32 {
        if self.muted {
            return 0.0;
        }
        let loudness = self.active_deck.as_ref().and_then(|d| d.loudness);
        let norm = compute_normalization_gain(loudness, self.normalization_enabled);
        self.volume * norm
    }

    fn refresh_target_gain(&mut self) {
        let target = self.effective_target_gain();
        self.gain_stage.set_target_gain(target);
    }

    fn flush_output_ring(&mut self) {
        self.rt_state.flush_requested.store(true, Ordering::Release);
        self.rt_state.underrun.store(false, Ordering::Release);
        self.awaiting_flush = true;
    }

    fn reset_watchdog(&mut self) {
        self.watchdog_last_frame = self.rt_state.played_frames.load(Ordering::Acquire);
        self.watchdog_last_advance = Instant::now();
    }

    fn unload_all(&mut self) {
        self.load_generation = self.load_generation.saturating_add(1);
        self.next_generation = self.next_generation.saturating_add(1);
        self.rt_state.playing.store(false, Ordering::Release);
        self.flush_output_ring();
        if let Some(mut deck) = self.active_deck.take() {
            deck.close();
        }
        if let Some(mut next) = self.next_deck.take() {
            next.close();
        }
        self.crossfade = None;
        self.pending_transition = None;
        self.equalizer.reset();
        self.report_buffering(false);
    }
}

fn push_interleaved_to_rtrb(output: &mut ActiveOutput, samples: &[f32]) -> usize {
    let mut pushed = 0usize;
    for &s in samples {
        if output.producer.push(s).is_ok() {
            pushed = pushed.saturating_add(1);
        } else {
            break;
        }
    }
    pushed
}
