//! Streaming audio engine: `symphonia 0.6` + statically linked `libopus` (`symphonia-adapter-libopus`),
//! seekable HTTP Range source (`encraw` AES-128-CTR capable), and lock-free `rtrb` + `cpal` output.
// Note: `unsafe_code` is set to `deny` via workspace lints (rather than `forbid`) to allow
// documented FFI boundaries if needed, per architecture section 2.1.

pub mod decoder;
pub mod http_source;
pub mod player;

pub use decoder::{AudioDecoderSession, AudioError, DecodedStreamInfo, build_codec_registry};
pub use http_source::HttpRangeMediaSource;
pub use player::{PlayOptions, PlaybackReport, play_session_blocking};
