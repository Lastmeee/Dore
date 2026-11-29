//! Streaming audio engine: ChunkStore, decryption, HLS, decoding, resampling, cpal output, and spectrum analysis.
// Note: `unsafe_code` is set to `deny` via workspace lints (rather than `forbid`) to allow
// documented FFI boundaries if needed (e.g. `libopus`), per architecture section 2.1.
