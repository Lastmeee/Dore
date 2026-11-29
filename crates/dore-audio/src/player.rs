//! Minimal lock-free `rtrb` + `cpal` playback prototype for Stage A7 audio verification.
//!
//! Real-time callback rules (architecture section 10.1):
//! - Zero heap allocations, zero locks, zero logging inside the `cpal` audio callback.
//! - Outputs silence (`0.0`) on ring-buffer underrun.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use rtrb::RingBuffer;

use crate::decoder::{AudioDecoderSession, AudioError, DecodedStreamInfo};

/// Options controlling the minimal A7 audio playback run.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlayOptions {
    /// Optional start offset to seek to prior to playback.
    pub seek_to: Option<Duration>,
    /// Optional maximum playback duration (useful for quick smoke checks).
    pub max_duration: Option<Duration>,
    /// Linear output volume gain (`0.0..=1.0`, default `0.85`).
    pub volume: f32,
}

impl PlayOptions {
    /// Creates default playback options (`volume = 0.85`).
    #[must_use]
    pub const fn standard() -> Self {
        Self {
            seek_to: None,
            max_duration: None,
            volume: 0.85,
        }
    }
}

/// Summary of a completed playback session.
#[derive(Debug, Clone)]
pub struct PlaybackReport {
    /// Probed source format/codec details.
    pub stream_info: DecodedStreamInfo,
    /// Active audio output device name.
    pub output_device: String,
    /// Device output sample rate in Hz.
    pub output_sample_rate: u32,
    /// Device output channels.
    pub output_channels: u16,
    /// Total PCM frames actually written to the output device.
    pub frames_played: u64,
}

/// Plays a probed [`AudioDecoderSession`] through the default system `cpal` output device
/// using a lock-free `rtrb` ring buffer.
pub fn play_session_blocking(
    mut session: AudioDecoderSession,
    options: PlayOptions,
) -> Result<PlaybackReport, AudioError> {
    if let Some(seek_pos) = options.seek_to {
        let _ = session.seek(seek_pos)?;
    }

    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| AudioError::OutputDevice("устройство вывода звука не найдено".to_owned()))?;
    let device_name = device.to_string();

    let supported = device
        .default_output_config()
        .map_err(|err| AudioError::OutputDevice(err.to_string()))?;
    let out_sample_rate = supported.sample_rate();
    let out_channels = supported.channels();
    let sample_format = supported.sample_format();
    let stream_config: StreamConfig = supported.into();

    // ~0.5 second lock-free ring buffer of interleaved `f32` output samples
    let ring_capacity = ((out_sample_rate as usize) * usize::from(out_channels) / 2).max(16_384);
    let (mut producer, mut consumer) = RingBuffer::<f32>::new(ring_capacity);

    let finished_decoding = Arc::new(AtomicBool::new(false));
    let output_drained = Arc::new(AtomicBool::new(false));
    let frames_played = Arc::new(AtomicU64::new(0));
    let volume = options.volume.clamp(0.0, 1.0);

    let finished_flag = Arc::clone(&finished_decoding);
    let drained_flag = Arc::clone(&output_drained);
    let frames_counter = Arc::clone(&frames_played);
    let ch_u64 = u64::from(out_channels.max(1));

    let err_fn = |err| {
        tracing::error!(error = %err, "cpal output stream error");
    };

    let stream = match sample_format {
        SampleFormat::F32 => device.build_output_stream(
            stream_config,
            move |data: &mut [f32], _| {
                let mut produced_samples = 0usize;
                for slot in data.iter_mut() {
                    if let Ok(sample) = consumer.pop() {
                        *slot = (sample * volume).clamp(-1.0, 1.0);
                        produced_samples = produced_samples.saturating_add(1);
                    } else {
                        *slot = 0.0;
                    }
                }
                frames_counter.fetch_add((produced_samples as u64) / ch_u64, Ordering::Relaxed);
                if produced_samples == 0 && finished_flag.load(Ordering::Acquire) {
                    drained_flag.store(true, Ordering::Release);
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            stream_config,
            move |data: &mut [i16], _| {
                let mut produced_samples = 0usize;
                for slot in data.iter_mut() {
                    if let Ok(sample) = consumer.pop() {
                        let clamped = (sample * volume).clamp(-1.0, 1.0);
                        *slot = (clamped * f32::from(i16::MAX)) as i16;
                        produced_samples = produced_samples.saturating_add(1);
                    } else {
                        *slot = 0;
                    }
                }
                frames_counter.fetch_add((produced_samples as u64) / ch_u64, Ordering::Relaxed);
                if produced_samples == 0 && finished_flag.load(Ordering::Acquire) {
                    drained_flag.store(true, Ordering::Release);
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_output_stream(
            stream_config,
            move |data: &mut [u16], _| {
                let mut produced_samples = 0usize;
                for slot in data.iter_mut() {
                    if let Ok(sample) = consumer.pop() {
                        let clamped = (sample * volume).clamp(-1.0, 1.0);
                        let normalized = (clamped + 1.0) * 0.5;
                        *slot = (normalized * f32::from(u16::MAX)) as u16;
                        produced_samples = produced_samples.saturating_add(1);
                    } else {
                        *slot = u16::MAX / 2;
                    }
                }
                frames_counter.fetch_add((produced_samples as u64) / ch_u64, Ordering::Relaxed);
                if produced_samples == 0 && finished_flag.load(Ordering::Acquire) {
                    drained_flag.store(true, Ordering::Release);
                }
            },
            err_fn,
            None,
        ),
        other => {
            return Err(AudioError::OutputDevice(format!(
                "неподдерживаемый формат сэмплов устройства: {other:?}"
            )));
        }
    }
    .map_err(|err| AudioError::OutputDevice(err.to_string()))?;

    stream
        .play()
        .map_err(|err| AudioError::OutputDevice(err.to_string()))?;

    let started = Instant::now();
    let mut raw_pcm = Vec::with_capacity(8192);
    let mut adapted_pcm = Vec::with_capacity(8192);

    loop {
        if let Some(limit) = options.max_duration
            && started.elapsed() >= limit
        {
            break;
        }

        if !session.next_pcm_f32(&mut raw_pcm)? {
            break;
        }

        let in_rate = session.info().sample_rate.max(1);
        let in_ch = session.info().channels.max(1);
        adapt_channels_and_resample(
            &raw_pcm,
            in_ch,
            in_rate,
            usize::from(out_channels.max(1)),
            out_sample_rate,
            &mut adapted_pcm,
        );

        let mut cursor = 0usize;
        while cursor < adapted_pcm.len() {
            if let Some(limit) = options.max_duration
                && started.elapsed() >= limit
            {
                break;
            }
            if let Some(&sample) = adapted_pcm.get(cursor) {
                match producer.push(sample) {
                    Ok(()) => cursor = cursor.saturating_add(1),
                    Err(_) => std::thread::sleep(Duration::from_millis(4)),
                }
            } else {
                break;
            }
        }
    }

    finished_decoding.store(true, Ordering::Release);
    let drain_deadline = Instant::now() + Duration::from_secs(2);
    while !output_drained.load(Ordering::Acquire) && Instant::now() < drain_deadline {
        if let Some(limit) = options.max_duration
            && started.elapsed() >= limit
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    drop(stream);

    Ok(PlaybackReport {
        stream_info: session.info().clone(),
        output_device: device_name,
        output_sample_rate: out_sample_rate,
        output_channels: out_channels,
        frames_played: frames_played.load(Ordering::Relaxed),
    })
}

/// Simple prototype channel mapper + linear resampler (replaced by high-quality `rubato` in Block C1).
pub(crate) fn adapt_channels_and_resample(
    input: &[f32],
    in_channels: usize,
    in_rate: u32,
    out_channels: usize,
    out_rate: u32,
    out: &mut Vec<f32>,
) {
    out.clear();
    if input.is_empty() || in_channels == 0 || out_channels == 0 || in_rate == 0 || out_rate == 0 {
        return;
    }

    let in_frames = input.len() / in_channels;
    if in_frames == 0 {
        return;
    }

    let ratio = f64::from(in_rate) / f64::from(out_rate);
    let out_frames = ((in_frames as f64) / ratio).round().max(1.0) as usize;
    out.reserve(out_frames.saturating_mul(out_channels));

    for out_f in 0..out_frames {
        let src_pos = (out_f as f64) * ratio;
        let idx0 = (src_pos.floor() as usize).min(in_frames.saturating_sub(1));
        let idx1 = (idx0.saturating_add(1)).min(in_frames.saturating_sub(1));
        let frac = (src_pos - (idx0 as f64)) as f32;

        for ch in 0..out_channels {
            let src_ch = ch.min(in_channels.saturating_sub(1));
            let s0 = input
                .get(idx0.saturating_mul(in_channels).saturating_add(src_ch))
                .copied()
                .unwrap_or(0.0);
            let s1 = input
                .get(idx1.saturating_mul(in_channels).saturating_add(src_ch))
                .copied()
                .unwrap_or(s0);
            out.push(s0 + (s1 - s0) * frac);
        }
    }
}
