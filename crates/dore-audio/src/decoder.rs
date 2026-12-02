//! Unified audio decoding pipeline backed by `symphonia 0.6` (`mp3`, `aac`, `flac`, `isomp4`,
//! `ogg`, `vorbis`) and statically linked `libopus` (`symphonia-adapter-libopus`).

use std::time::Duration;

use dore_domain::ContainerHint;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
#[cfg(feature = "libopus")]
use symphonia::core::common::Tier;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase};
#[cfg(feature = "libopus")]
use symphonia_adapter_libopus::OpusDecoder;

/// Errors raised while probing, decoding, seeking, or playing audio streams.
#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    /// Failed to probe or open container format.
    #[error("не удалось открыть контейнер аудио: {0}")]
    ProbeFailed(String),

    /// Container has no supported audio track.
    #[error("аудиодорожка не найдена в потоке")]
    NoAudioTrack,

    /// Codec decoder initialization failed.
    #[error("не удалось инициализировать декодер: {0}")]
    DecoderInit(String),

    /// Seeking failed or is unsupported by the media source.
    #[error("ошибка перемотки аудиопотока: {0}")]
    SeekFailed(String),

    /// Audio output device (`cpal`) initialization or streaming failed.
    #[error("ошибка аудиоустройства: {0}")]
    OutputDevice(String),

    /// Underlying I/O or network failure.
    #[error("ошибка ввода-вывода аудио: {0}")]
    Io(String),
}

/// Basic PCM stream parameters reported after probing a media source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedStreamInfo {
    /// Demuxer short format name (e.g. `"flac"`, `"isomp4"`, `"ogg"`, `"mp3"`).
    pub format_name: String,
    /// Decoder short name (e.g. `"flac"`, `"aac"`, `"mp3"`, `"libopus"`).
    pub decoder_name: String,
    /// Sample rate in Hz (e.g. `44100` or `48000`).
    pub sample_rate: u32,
    /// Channel count (`1` mono, `2` stereo, etc.).
    pub channels: usize,
    /// Total track duration if known from container headers.
    pub duration: Option<Duration>,
}

/// Builds the workspace's [`CodecRegistry`] combining all enabled pure-Rust Symphonia codecs
/// with the statically linked `libopus` adapter registered at `Tier::Fallback`.
#[must_use]
pub fn build_codec_registry() -> CodecRegistry {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    #[cfg(feature = "libopus")]
    registry.register_audio_decoder_at_tier::<OpusDecoder>(Tier::Fallback);
    registry
}

/// Stateful demuxer + decoder session capable of streaming interleaved `f32` PCM frames
/// and seeking accurately across local files or seekable HTTP Range sources.
pub struct AudioDecoderSession {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    info: DecodedStreamInfo,
    consecutive_decode_errors: u32,
}

fn symphonia_time_to_std(time: Time) -> Option<Duration> {
    let total_nanos = u128::try_from(time.as_nanos()).ok()?;
    let secs = u64::try_from(total_nanos / 1_000_000_000).ok()?;
    let nanos = u32::try_from(total_nanos % 1_000_000_000).ok()?;
    Some(Duration::new(secs, nanos))
}

impl AudioDecoderSession {
    /// Opens `source` using an optional [`ContainerHint`] or file extension hint.
    pub fn open(
        source: Box<dyn MediaSource>,
        container_hint: Option<ContainerHint>,
        extension_hint: Option<&str>,
    ) -> Result<Self, AudioError> {
        let mut hint = Hint::new();
        if let Some(ext) = extension_hint.map(str::trim).filter(|s| !s.is_empty()) {
            hint.with_extension(ext);
        } else if let Some(ch) = container_hint {
            let ext = match ch {
                ContainerHint::Mp3 => "mp3",
                ContainerHint::Adts => "aac",
                ContainerHint::Flac => "flac",
                ContainerHint::Mp4 => "mp4",
                ContainerHint::Ogg => "ogg",
            };
            hint.with_extension(ext);
        }

        let mss = MediaSourceStream::new(source, Default::default());
        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|err| AudioError::ProbeFailed(err.to_string()))?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or(AudioError::NoAudioTrack)?;
        let track_id = track.id;

        let audio_params = match &track.codec_params {
            Some(CodecParameters::Audio(params)) => params.clone(),
            _ => return Err(AudioError::NoAudioTrack),
        };

        let registries = build_codec_registry();
        let decoder = registries
            .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
            .map_err(|err| AudioError::DecoderInit(err.to_string()))?;

        let sample_rate = audio_params.sample_rate.unwrap_or(44_100);
        let channels = audio_params
            .channels
            .as_ref()
            .map_or(2, |c| c.count().max(1));

        let duration = match (track.time_base, track.duration) {
            (Some(tb), Some(dur_ticks)) => {
                tb.calc_duration(dur_ticks).and_then(symphonia_time_to_std)
            }
            _ => None,
        };

        let time_base = track.time_base;
        let info = DecodedStreamInfo {
            format_name: format.format_info().short_name.to_owned(),
            decoder_name: decoder.codec_info().short_name.to_owned(),
            sample_rate,
            channels,
            duration,
        };

        Ok(Self {
            format,
            decoder,
            track_id,
            time_base,
            info,
            consecutive_decode_errors: 0,
        })
    }

    /// Returns probed format, decoder, sample rate, channel count, and container duration.
    #[must_use]
    pub fn info(&self) -> &DecodedStreamInfo {
        &self.info
    }

    /// Seeks to `target` playback position and resets decoder state.
    pub fn seek(&mut self, target: Duration) -> Result<Duration, AudioError> {
        let secs = i64::try_from(target.as_secs()).unwrap_or(i64::MAX);
        let time = Time::try_new(secs, target.subsec_nanos())
            .ok_or_else(|| AudioError::SeekFailed("некорректная позиция перемотки".to_owned()))?;
        let seeked = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|err| AudioError::SeekFailed(err.to_string()))?;

        self.decoder.reset();
        self.consecutive_decode_errors = 0;

        let actual = self
            .time_base
            .and_then(|tb| tb.calc_time(seeked.actual_ts))
            .and_then(symphonia_time_to_std)
            .unwrap_or(target);
        Ok(actual)
    }

    /// Decodes the next audio packet into interleaved `f32` samples appended to `out`.
    ///
    /// Returns `Ok(true)` if samples were produced, or `Ok(false)` upon clean EOF.
    /// Single-packet decode errors are skipped (up to 16 consecutive errors) per architecture section 2.4.
    pub fn next_pcm_f32(&mut self, out: &mut Vec<f32>) -> Result<bool, AudioError> {
        out.clear();

        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(pkt)) => pkt,
                Ok(None) => return Ok(false),
                Err(SymphoniaError::IoError(io_err))
                    if io_err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(false);
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => return Err(AudioError::Io(err.to_string())),
            };

            if packet.track_id != self.track_id {
                continue;
            }

            match self.decoder.decode(&packet) {
                Ok(audio_buf) => {
                    self.consecutive_decode_errors = 0;
                    if audio_buf.frames() == 0 {
                        continue;
                    }
                    // Update live spec in case container header lacked initial rate/channels
                    self.info.sample_rate = audio_buf.spec().rate();
                    self.info.channels = audio_buf.spec().channels().count().max(1);
                    audio_buf.copy_to_vec_interleaved(out);
                    return Ok(true);
                }
                Err(SymphoniaError::DecodeError(msg)) => {
                    self.consecutive_decode_errors =
                        self.consecutive_decode_errors.saturating_add(1);
                    tracing::warn!(
                        error = msg,
                        consecutive = self.consecutive_decode_errors,
                        "skipping corrupted audio packet"
                    );
                    if self.consecutive_decode_errors >= 16 {
                        return Err(AudioError::Io(format!(
                            "слишком много ошибок декодирования подряд: {msg}"
                        )));
                    }
                }
                Err(SymphoniaError::IoError(io_err))
                    if io_err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(false);
                }
                Err(err) => return Err(AudioError::Io(err.to_string())),
            }
        }
    }
}
