//! Streaming audio engine: `ChunkStore` (RAM + disk LRU, encrypted-at-rest),
//! seekable HTTP Range & HLS (`#EXT-X-MAP`) fetchers with `403`/`410`/`expires_at` re-resolve,
//! `symphonia 0.6` + static `libopus`, `rubato` FFT resampling, EBU R128 normalization & soft limiter,
//! lock-free `rtrb` + `cpal` real-time output, gapless/crossfade, device hot-swap, watchdog,
//! and 60 Hz 32-band `rustfft` analyzer.
// Note: `unsafe_code` is set to `deny` via workspace lints (rather than `forbid`) to allow
// documented FFI boundaries if needed, per architecture section 2.1.

pub mod analyzer;
pub mod chunk_store;
pub mod crypto;
pub mod decoder;
pub mod dsp;
pub mod engine;
pub mod fetcher;
pub mod hls;
pub mod http_source;
pub mod metadata;
pub mod offline;
pub mod player;

pub use analyzer::{FFT_SIZE, SPECTRUM_BANDS, SpectrumAnalyzer, SpectrumSnapshot};
pub use chunk_store::{
    CHUNK_SIZE, ChunkStore, ChunkStoreConfig, DEFAULT_DISK_CACHE_BYTES, DEFAULT_RAM_CACHE_BYTES,
    RangeMap,
};
pub use crypto::{apply_optional_decryption, decrypt_aes128_ctr_at_offset};
pub use decoder::{AudioDecoderSession, AudioError, DecodedStreamInfo, build_codec_registry};
pub use dsp::{
    DspResampler, EQ_BAND_COUNT, EQ_BAND_FREQUENCIES_HZ, EQ_MAX_GAIN_DB, EQ_MIN_GAIN_DB,
    EqualizerParams, GainAndLimiter, GraphicEqualizer, LoudnessMeter, TARGET_LUFS,
    UNMEASURED_DEFAULT_GAIN, compute_normalization_gain, soft_limit_sample,
};
pub use engine::{
    AudioEngineConfig, AudioEngineHandle, AudioEvent, AudioInputSource, DEFAULT_WATCHDOG_TIMEOUT,
    PlaybackTelemetry, TrackLoadRequest,
};
pub use fetcher::{
    ChunkedProgressiveMediaSource, DEFAULT_CHUNK_WAIT_TIMEOUT, NoopReResolver,
    ProgressiveStreamSession, StreamReResolver, StreamRuntimeHooks, build_progressive_stream_key,
};
pub use hls::{HlsAudioStream, HlsByteRange, HlsInitMap, HlsManifest, HlsSegment, parse_hls_playlist};
pub use http_source::HttpRangeMediaSource;
pub use metadata::{
    LocalTrackMetadata, SUPPORTED_LOCAL_AUDIO_EXTENSIONS, is_supported_local_audio_path,
    probe_local_audio_file,
};
pub use offline::{OfflineDownloadResult, download_resolved_stream_to_file, offline_file_extension};
pub use player::{PlayOptions, PlaybackReport, play_session_blocking};
