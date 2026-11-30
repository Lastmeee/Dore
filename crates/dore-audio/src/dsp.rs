//! Audio DSP chain: channel adaptation, high-quality `rubato 5.1` FFT resampling,
//! EBU R128 loudness normalization + live LUFS measurement (for SoundCloud),
//! click-free volume smoothing, and always-on soft knee limiter (architecture section 10.5).

use dore_domain::Loudness;
use rubato::audioadapter_buffers::direct::{InterleavedSlice, SequentialSliceOfVecs};
use rubato::{Fft, FixedSync, Indexing, Resampler};

/// Target integrated loudness in LUFS (streaming industry standard `-14.0 LUFS`).
pub const TARGET_LUFS: f32 = -14.0;

/// Default headroom gain applied to unmeasured streams (e.g. SoundCloud before first full play)
/// when loudness normalization is enabled (`-2.0 dB`).
pub const UNMEASURED_DEFAULT_GAIN: f32 = 0.794_328_2;

/// Soft-limiter knee threshold (`~ -1.4 dBFS`). Samples below this pass completely untouched.
const LIMITER_THRESHOLD: f32 = 0.85;
/// Soft-limiter ceiling strictly below `1.0` to guarantee zero digital clipping.
const LIMITER_CEILING: f32 = 0.985;

/// Computes linear gain from optional EBU R128 loudness metadata and normalization toggle.
#[must_use]
pub fn compute_normalization_gain(loudness: Option<Loudness>, enabled: bool) -> f32 {
    if !enabled {
        return 1.0;
    }

    let Some(l) = loudness else {
        return UNMEASURED_DEFAULT_GAIN;
    };

    if !l.integrated_lufs.is_finite() {
        return UNMEASURED_DEFAULT_GAIN;
    }

    let mut gain_db = (TARGET_LUFS - l.integrated_lufs).clamp(-18.0, 9.0);
    // Avoid pushing true peak past -1.0 dBTP when applying positive makeup gain
    if let Some(tp) = l.true_peak_db
        && tp.is_finite()
    {
        let max_gain_db = (-1.0 - tp).max(-18.0);
        gain_db = gain_db.min(max_gain_db);
    }

    10.0_f32.powf(gain_db / 20.0)
}

/// Always-on soft-knee limiter preventing hard digital clipping while remaining linear below `-1.4 dBFS`.
#[inline]
#[must_use]
pub fn soft_limit_sample(sample: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    let abs = sample.abs();
    if abs <= LIMITER_THRESHOLD {
        return sample;
    }
    let headroom = LIMITER_CEILING - LIMITER_THRESHOLD;
    let excess = (abs - LIMITER_THRESHOLD) / headroom;
    let shaped = LIMITER_THRESHOLD + headroom * excess.tanh();
    sample.signum() * shaped.min(LIMITER_CEILING)
}

/// Stateful channel-count mapper, `rubato` FFT resampler, and integrated loudness meter.
pub struct DspResampler {
    in_rate: u32,
    out_rate: u32,
    in_channels: usize,
    out_channels: usize,
    resampler: Option<Fft<f32>>,
    /// Buffered channel-adapted interleaved samples awaiting a full `rubato` input chunk.
    pending_interleaved: Vec<f32>,
    /// Reusable deinterleaved output buffers for `rubato::process_into_buffer`.
    deinterleaved_out: Vec<Vec<f32>>,
    chunk_frames: usize,
}

impl DspResampler {
    /// Constructs a new [`DspResampler`] converting `(in_rate, in_channels)` to `(out_rate, out_channels)`.
    #[must_use]
    pub fn new(in_rate: u32, in_channels: usize, out_rate: u32, out_channels: usize) -> Self {
        let in_rate = in_rate.max(8_000);
        let out_rate = out_rate.max(8_000);
        let in_channels = in_channels.max(1);
        let out_channels = out_channels.max(1);
        let chunk_frames = 1024usize;

        let resampler = if in_rate != out_rate {
            match Fft::<f32>::new(
                in_rate as usize,
                out_rate as usize,
                chunk_frames,
                out_channels,
                FixedSync::Input,
            ) {
                Ok(r) => Some(r),
                Err(err) => {
                    tracing::warn!(
                        in_rate,
                        out_rate,
                        error = %err,
                        "rubato Fft initialization failed; falling back to linear interpolation"
                    );
                    None
                }
            }
        } else {
            None
        };

        let out_frame_cap = resampler
            .as_ref()
            .map_or(chunk_frames * 2, |r| r.output_frames_max().max(chunk_frames));
        let deinterleaved_out = vec![vec![0.0f32; out_frame_cap]; out_channels];

        Self {
            in_rate,
            out_rate,
            in_channels,
            out_channels,
            resampler,
            pending_interleaved: Vec::with_capacity(chunk_frames * out_channels * 2),
            deinterleaved_out,
            chunk_frames,
        }
    }

    /// Returns `true` if stream parameters still match this resampler instance.
    #[must_use]
    pub const fn matches(&self, in_rate: u32, in_channels: usize, out_rate: u32, out_channels: usize) -> bool {
        self.in_rate == in_rate
            && self.in_channels == in_channels
            && self.out_rate == out_rate
            && self.out_channels == out_channels
    }

    /// Clears internal resampler delay buffers (called on seek).
    pub fn reset(&mut self) {
        self.pending_interleaved.clear();
        if let Some(r) = &mut self.resampler {
            r.reset();
        }
    }

    /// Processes decoded interleaved `input` samples, appending channel-adapted and resampled
    /// interleaved output samples into `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();
        if input.is_empty() {
            return;
        }

        // Fast path: identical sample rate
        if self.in_rate == self.out_rate {
            map_channels_interleaved(input, self.in_channels, self.out_channels, out);
            return;
        }

        // Fallback linear interpolation if rubato could not be constructed for exotic rates
        if self.resampler.is_none() {
            let mut mapped = Vec::with_capacity((input.len() / self.in_channels) * self.out_channels);
            map_channels_interleaved(input, self.in_channels, self.out_channels, &mut mapped);
            linear_resample_fallback(
                &mapped,
                self.out_channels,
                self.in_rate,
                self.out_rate,
                out,
            );
            return;
        }

        // Stage channel-mapped samples into pending buffer
        let before_len = self.pending_interleaved.len();
        map_channels_interleaved_append(
            input,
            self.in_channels,
            self.out_channels,
            &mut self.pending_interleaved,
        );
        if self.pending_interleaved.len() == before_len {
            return;
        }

        self.drain_full_chunks(out);
    }

    /// Flushes any remaining partial buffered frames at EOF through the resampler.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        out.clear();
        self.drain_full_chunks(out);

        let Some(resampler) = &mut self.resampler else {
            self.pending_interleaved.clear();
            return;
        };

        let ch = self.out_channels;
        let rem_frames = self.pending_interleaved.len() / ch;
        if rem_frames == 0 {
            return;
        }

        let needed_frames = resampler.input_frames_next();
        let needed_samples = needed_frames.saturating_mul(ch);
        if self.pending_interleaved.len() < needed_samples {
            self.pending_interleaved.resize(needed_samples, 0.0);
        }

        let indexing = Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: Some(rem_frames),
            active_channels_mask: None,
        };

        if let Some(in_slice) = self.pending_interleaved.get(..needed_samples)
            && let Ok(in_adapter) = InterleavedSlice::new(in_slice, ch, needed_frames)
        {
            let max_out = resampler.output_frames_max();
            for plane in &mut self.deinterleaved_out {
                if plane.len() < max_out {
                    plane.resize(max_out, 0.0);
                }
            }
            if let Ok(mut out_adapter) =
                SequentialSliceOfVecs::new_mut(&mut self.deinterleaved_out, ch, max_out)
                && let Ok((_, produced_frames)) =
                    resampler.process_into_buffer(&in_adapter, &mut out_adapter, Some(&indexing))
            {
                append_deinterleaved_to_interleaved(&self.deinterleaved_out, ch, produced_frames, out);
            }
        }
        self.pending_interleaved.clear();
    }

    fn drain_full_chunks(&mut self, out: &mut Vec<f32>) {
        let Some(resampler) = &mut self.resampler else {
            return;
        };
        let ch = self.out_channels;

        loop {
            let needed_frames = resampler.input_frames_next().max(1);
            let needed_samples = needed_frames.saturating_mul(ch);
            if self.pending_interleaved.len() < needed_samples {
                break;
            }

            let Some(chunk_slice) = self.pending_interleaved.get(..needed_samples) else {
                break;
            };
            let Ok(in_adapter) = InterleavedSlice::new(chunk_slice, ch, needed_frames) else {
                break;
            };

            let max_out = resampler.output_frames_max().max(self.chunk_frames);
            for plane in &mut self.deinterleaved_out {
                if plane.len() < max_out {
                    plane.resize(max_out, 0.0);
                }
            }

            let produced_frames = match SequentialSliceOfVecs::new_mut(
                &mut self.deinterleaved_out,
                ch,
                max_out,
            ) {
                Ok(mut out_adapter) => resampler
                    .process_into_buffer(&in_adapter, &mut out_adapter, None)
                    .map_or(0, |(_, out_f)| out_f),
                Err(_) => 0,
            };

            append_deinterleaved_to_interleaved(&self.deinterleaved_out, ch, produced_frames, out);
            self.pending_interleaved.drain(..needed_samples);
        }
    }
}

/// Click-free volume & normalization gain processor with always-on soft limiter.
pub struct GainAndLimiter {
    current_gain: f32,
    target_gain: f32,
    /// Per-sample smoothing coefficient (~5 ms ramp at 48 kHz).
    ramp_step: f32,
}

impl GainAndLimiter {
    /// Creates a new gain + soft limiter stage initialized at `initial_gain`.
    #[must_use]
    pub fn new(initial_gain: f32, sample_rate: u32) -> Self {
        let ramp_samples = (f32::from(5u16) * (sample_rate.max(8_000) as f32) / 1000.0).max(1.0);
        Self {
            current_gain: initial_gain.max(0.0),
            target_gain: initial_gain.max(0.0),
            ramp_step: 1.0 / ramp_samples,
        }
    }

    /// Sets the target combined linear gain (`user_volume * mute_factor * norm_gain`).
    pub fn set_target_gain(&mut self, gain: f32) {
        self.target_gain = if gain.is_finite() { gain.max(0.0) } else { 0.0 };
    }

    /// Applies smoothed gain and always-on soft limiting in-place across interleaved frames.
    pub fn process_in_place(&mut self, samples: &mut [f32], channels: usize) {
        let ch = channels.max(1);
        for frame in samples.chunks_mut(ch) {
            let diff = self.target_gain - self.current_gain;
            if diff.abs() <= self.ramp_step {
                self.current_gain = self.target_gain;
            } else {
                self.current_gain += diff.signum() * self.ramp_step;
            }
            for s in frame.iter_mut() {
                *s = soft_limit_sample(*s * self.current_gain);
            }
        }
    }
}

/// Lightweight integrated loudness estimator (computes approximate LUFS during full playback
/// for SoundCloud tracks lacking server-side R128 metadata, architecture section 10.5).
#[derive(Debug, Default, Clone)]
pub struct LoudnessMeter {
    sum_squares: f64,
    sample_count: u64,
}

impl LoudnessMeter {
    /// Accumulates raw pre-volume decoded PCM samples.
    pub fn push(&mut self, samples: &[f32]) {
        for &s in samples {
            if s.is_finite() {
                let d = f64::from(s);
                self.sum_squares += d * d;
                self.sample_count = self.sample_count.saturating_add(1);
            }
        }
    }

    /// Resets accumulated statistics (e.g. on track change).
    pub fn reset(&mut self) {
        self.sum_squares = 0.0;
        self.sample_count = 0;
    }

    /// Computes estimated integrated LUFS if enough audio (>= 1 second at 44.1 kHz stereo) was observed.
    #[must_use]
    pub fn estimated_lufs(&self) -> Option<f32> {
        if self.sample_count < 44_100 {
            return None;
        }
        let mean_sq = self.sum_squares / (self.sample_count as f64);
        if mean_sq <= 1e-10 {
            return None;
        }
        let lufs = (-0.691 + 10.0 * mean_sq.log10()) as f32;
        if lufs.is_finite() {
            Some(lufs.clamp(-60.0, 0.0))
        } else {
            None
        }
    }
}

fn map_channels_interleaved(input: &[f32], in_ch: usize, out_ch: usize, out: &mut Vec<f32>) {
    out.clear();
    map_channels_interleaved_append(input, in_ch, out_ch, out);
}

fn map_channels_interleaved_append(input: &[f32], in_ch: usize, out_ch: usize, out: &mut Vec<f32>) {
    if in_ch == out_ch {
        out.extend_from_slice(input);
        return;
    }
    let frames = input.len() / in_ch;
    out.reserve(frames.saturating_mul(out_ch));
    for frame in input.chunks_exact(in_ch) {
        if out_ch == 1 {
            // Downmix to mono
            let sum: f32 = frame.iter().copied().sum();
            out.push(sum / (in_ch as f32));
        } else if in_ch == 1 {
            // Duplicate mono across output channels
            let s = frame.first().copied().unwrap_or(0.0);
            for _ in 0..out_ch {
                out.push(s);
            }
        } else {
            for ch in 0..out_ch {
                let s = frame
                    .get(ch.min(in_ch.saturating_sub(1)))
                    .copied()
                    .unwrap_or(0.0);
                out.push(s);
            }
        }
    }
}

fn append_deinterleaved_to_interleaved(
    planes: &[Vec<f32>],
    channels: usize,
    frames: usize,
    out: &mut Vec<f32>,
) {
    out.reserve(frames.saturating_mul(channels));
    for f in 0..frames {
        for ch in 0..channels {
            let sample = planes
                .get(ch)
                .and_then(|plane| plane.get(f))
                .copied()
                .unwrap_or(0.0);
            out.push(sample);
        }
    }
}

fn linear_resample_fallback(
    input: &[f32],
    channels: usize,
    in_rate: u32,
    out_rate: u32,
    out: &mut Vec<f32>,
) {
    let in_frames = input.len() / channels.max(1);
    if in_frames == 0 {
        return;
    }
    let ratio = f64::from(in_rate) / f64::from(out_rate);
    let out_frames = ((in_frames as f64) / ratio).round().max(1.0) as usize;
    out.reserve(out_frames.saturating_mul(channels));

    for out_f in 0..out_frames {
        let src_pos = (out_f as f64) * ratio;
        let idx0 = (src_pos.floor() as usize).min(in_frames.saturating_sub(1));
        let idx1 = (idx0.saturating_add(1)).min(in_frames.saturating_sub(1));
        let frac = (src_pos - (idx0 as f64)) as f32;
        for ch in 0..channels {
            let s0 = input
                .get(idx0.saturating_mul(channels).saturating_add(ch))
                .copied()
                .unwrap_or(0.0);
            let s1 = input
                .get(idx1.saturating_mul(channels).saturating_add(ch))
                .copied()
                .unwrap_or(s0);
            out.push(s0 + (s1 - s0) * frac);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn soft_limiter_passes_nominal_signal_and_prevents_clipping() {
        assert!((soft_limit_sample(0.5) - 0.5).abs() < 1e-6);
        assert!((soft_limit_sample(-0.8) - (-0.8)).abs() < 1e-6);

        let loud = soft_limit_sample(5.0);
        assert!(loud > LIMITER_THRESHOLD && loud <= LIMITER_CEILING);
        let loud_neg = soft_limit_sample(-10.0);
        assert!((-LIMITER_CEILING..-LIMITER_THRESHOLD).contains(&loud_neg));
        assert_eq!(soft_limit_sample(f32::NAN), 0.0);
    }

    #[test]
    fn r128_normalization_attenuates_loud_master_and_respects_true_peak() {
        let loud = Loudness {
            integrated_lufs: -8.0,
            true_peak_db: Some(-0.1),
        };
        let gain = compute_normalization_gain(Some(loud), true);
        // -14 - (-8) = -6 dB -> ~0.501
        assert!((gain - 0.501_187).abs() < 0.01);

        // Disabled -> unity gain
        assert!((compute_normalization_gain(Some(loud), false) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn rubato_fft_resampler_converts_44100_to_48000_cleanly() {
        let mut resampler = DspResampler::new(44_100, 2, 48_000, 2);
        let in_frames = 4410usize; // 0.1s of 440 Hz stereo sine
        let mut input = Vec::with_capacity(in_frames * 2);
        for i in 0..in_frames {
            let t = (i as f32) / 44_100.0;
            let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.5;
            input.push(s);
            input.push(s);
        }

        let mut out = Vec::new();
        let mut collected = Vec::new();
        resampler.process(&input, &mut out);
        collected.extend_from_slice(&out);
        resampler.flush(&mut out);
        collected.extend_from_slice(&out);

        let out_frames = collected.len() / 2;
        assert!(
            (4_000..=5_600).contains(&out_frames),
            "unexpected resampled frame count: {out_frames}"
        );
        let peak = collected.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak > 0.35 && peak < 0.65, "unexpected peak: {peak}");
    }
}
