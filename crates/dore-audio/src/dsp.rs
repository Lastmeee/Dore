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

/// Number of bands in Dore's 10-band graphic equalizer.
pub const EQ_BAND_COUNT: usize = 10;

/// Center / shelf frequencies (Hz) for the 10-band graphic equalizer.
pub const EQ_BAND_FREQUENCIES_HZ: [f32; EQ_BAND_COUNT] = [
    32.0, 64.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

/// Minimum equalizer gain in decibels.
pub const EQ_MIN_GAIN_DB: f32 = -12.0;

/// Maximum equalizer gain in decibels.
pub const EQ_MAX_GAIN_DB: f32 = 12.0;

/// Parameters for the 10-band graphic equalizer.
#[derive(Debug, Clone, PartialEq)]
pub struct EqualizerParams {
    /// Whether the equalizer stage is enabled.
    pub enabled: bool,
    /// Preamp gain in dB (`-12.0..=+12.0`).
    pub preamp_db: f32,
    /// Per-band gain in dB (`-12.0..=+12.0`).
    pub band_gains_db: [f32; EQ_BAND_COUNT],
}

impl Default for EqualizerParams {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp_db: 0.0,
            band_gains_db: [0.0; EQ_BAND_COUNT],
        }
    }
}

impl EqualizerParams {
    /// Clamps finite gains into `[EQ_MIN_GAIN_DB, EQ_MAX_GAIN_DB]` and replaces non-finite values with `0.0`.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let clamp_db = |v: f32| {
            if v.is_finite() {
                v.clamp(EQ_MIN_GAIN_DB, EQ_MAX_GAIN_DB)
            } else {
                0.0
            }
        };
        let mut band_gains_db = [0.0; EQ_BAND_COUNT];
        for (dst, &src) in band_gains_db.iter_mut().zip(self.band_gains_db.iter()) {
            *dst = clamp_db(src);
        }
        Self {
            enabled: self.enabled,
            preamp_db: clamp_db(self.preamp_db),
            band_gains_db,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Default for BiquadCoeffs {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl BiquadCoeffs {
    const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    /// Computes Audio EQ Cookbook biquad coefficients for band `band_index`.
    fn for_band(band_index: usize, freq_hz: f64, sample_rate: u32, gain_db: f32) -> Self {
        if sample_rate == 0 || !gain_db.is_finite() || gain_db.abs() < 0.05 {
            return Self::IDENTITY;
        }
        let fs = f64::from(sample_rate);
        if freq_hz <= 0.0 || freq_hz >= fs * 0.475 {
            return Self::IDENTITY;
        }

        let a = 10.0_f64.powf(f64::from(gain_db) / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * freq_hz / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();

        let (b0, b1, b2, a0, a1, a2) = if band_index == 0 {
            // Low-shelf (S = 1.0)
            let alpha = sin_w0 / 2.0 * std::f64::consts::SQRT_2;
            let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
            (
                a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
                a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
                (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
            )
        } else if band_index + 1 >= EQ_BAND_COUNT {
            // High-shelf (S = 1.0)
            let alpha = sin_w0 / 2.0 * std::f64::consts::SQRT_2;
            let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
            (
                a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
                a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
                (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
            )
        } else {
            // Peaking EQ (Q = 1.414)
            let q = 1.414_f64;
            let alpha = sin_w0 / (2.0 * q);
            (
                1.0 + alpha * a,
                -2.0 * cos_w0,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cos_w0,
                1.0 - alpha / a,
            )
        };

        if a0.abs() < 1e-12 || !a0.is_finite() {
            return Self::IDENTITY;
        }
        let inv_a0 = 1.0 / a0;
        Self {
            b0: b0 * inv_a0,
            b1: b1 * inv_a0,
            b2: b2 * inv_a0,
            a1: a1 * inv_a0,
            a2: a2 * inv_a0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct BiquadState {
    z1: f64,
    z2: f64,
}

impl BiquadState {
    #[inline]
    fn process(&mut self, x: f64, c: &BiquadCoeffs) -> f64 {
        let y = c.b0 * x + self.z1;
        let mut next_z1 = c.b1 * x - c.a1 * y + self.z2;
        let mut next_z2 = c.b2 * x - c.a2 * y;
        if next_z1.abs() < 1e-25 {
            next_z1 = 0.0;
        }
        if next_z2.abs() < 1e-25 {
            next_z2 = 0.0;
        }
        self.z1 = next_z1;
        self.z2 = next_z2;
        y
    }
}

/// 10-band biquad graphic equalizer operating on interleaved PCM frames before the soft limiter.
pub struct GraphicEqualizer {
    sample_rate: u32,
    channels: usize,
    params: EqualizerParams,
    preamp_linear: f32,
    coeffs: [BiquadCoeffs; EQ_BAND_COUNT],
    band_active: [bool; EQ_BAND_COUNT],
    states: Vec<[BiquadState; EQ_BAND_COUNT]>,
}

impl GraphicEqualizer {
    /// Creates a new [`GraphicEqualizer`] for `(sample_rate, channels)`.
    #[must_use]
    pub fn new(sample_rate: u32, channels: usize, params: EqualizerParams) -> Self {
        let sample_rate = sample_rate.max(8_000);
        let channels = channels.max(1);
        let mut eq = Self {
            sample_rate,
            channels,
            params: EqualizerParams::default(),
            preamp_linear: 1.0,
            coeffs: [BiquadCoeffs::IDENTITY; EQ_BAND_COUNT],
            band_active: [false; EQ_BAND_COUNT],
            states: vec![[BiquadState::default(); EQ_BAND_COUNT]; channels],
        };
        eq.set_params(params);
        eq
    }

    /// Updates equalizer parameters without clearing filter delay lines (click-free live edits).
    pub fn set_params(&mut self, params: EqualizerParams) {
        let clean = params.sanitized();
        self.preamp_linear = if clean.preamp_db.abs() < 0.05 {
            1.0
        } else {
            10.0_f32.powf(clean.preamp_db / 20.0)
        };
        self.params = clean;
        self.recompute_coeffs();
    }

    /// Recomputes coefficients and resizes channel state only when format changes.
    pub fn configure_format(&mut self, sample_rate: u32, channels: usize) {
        let sample_rate = sample_rate.max(8_000);
        let channels = channels.max(1);
        if self.sample_rate == sample_rate && self.channels == channels {
            return;
        }
        self.sample_rate = sample_rate;
        self.channels = channels;
        self.states = vec![[BiquadState::default(); EQ_BAND_COUNT]; channels];
        self.recompute_coeffs();
    }

    /// Zeros all biquad filter delay lines (e.g. on seek or track switch).
    pub fn reset(&mut self) {
        for ch_states in &mut self.states {
            for st in ch_states.iter_mut() {
                *st = BiquadState::default();
            }
        }
    }

    /// Returns `true` when the equalizer is enabled and at least one band or preamp is non-flat.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.params.enabled
            && (self.params.preamp_db.abs() >= 0.05 || self.band_active.iter().any(|&a| a))
    }

    /// Processes interleaved PCM samples in place.
    pub fn process_in_place(&mut self, samples: &mut [f32], channels: usize) {
        if !self.is_active() || channels == 0 || samples.is_empty() {
            return;
        }
        if self.states.len() != channels {
            self.channels = channels;
            self.states = vec![[BiquadState::default(); EQ_BAND_COUNT]; channels];
        }
        let preamp = f64::from(self.preamp_linear);
        for frame in samples.chunks_mut(channels) {
            for (sample, ch_states) in frame.iter_mut().zip(self.states.iter_mut()) {
                let mut x = if sample.is_finite() {
                    f64::from(*sample) * preamp
                } else {
                    0.0
                };
                for ((st, coeff), &active) in ch_states
                    .iter_mut()
                    .zip(self.coeffs.iter())
                    .zip(self.band_active.iter())
                {
                    if active {
                        x = st.process(x, coeff);
                    }
                }
                let out = x as f32;
                *sample = if out.is_finite() { out } else { 0.0 };
            }
        }
    }

    fn recompute_coeffs(&mut self) {
        for (idx, ((&freq, &gain_db), (coeff_out, active_out))) in EQ_BAND_FREQUENCIES_HZ
            .iter()
            .zip(self.params.band_gains_db.iter())
            .zip(self.coeffs.iter_mut().zip(self.band_active.iter_mut()))
            .enumerate()
        {
            let active = gain_db.abs() >= 0.05
                && f64::from(freq) < f64::from(self.sample_rate) * 0.475;
            *active_out = active;
            *coeff_out = if active {
                BiquadCoeffs::for_band(idx, f64::from(freq), self.sample_rate, gain_db)
            } else {
                BiquadCoeffs::IDENTITY
            };
        }
    }
}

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
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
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

    fn generate_sine_stereo(freq_hz: f32, sample_rate: u32, frames: usize, amp: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = (i as f32) / (sample_rate as f32);
            let s = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp;
            out.push(s);
            out.push(s);
        }
        out
    }

    fn rms(samples: &[f32]) -> f32 {
        let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        ((sum / (samples.len().max(1) as f64)).sqrt()) as f32
    }

    #[test]
    fn equalizer_disabled_and_flat_pass_samples_untouched() {
        let src = generate_sine_stereo(1000.0, 48_000, 2048, 0.25);

        let mut eq_off = GraphicEqualizer::new(48_000, 2, EqualizerParams::default());
        let mut buf_off = src.clone();
        eq_off.process_in_place(&mut buf_off, 2);
        assert_eq!(buf_off, src);

        let mut eq_flat = GraphicEqualizer::new(
            48_000,
            2,
            EqualizerParams {
                enabled: true,
                preamp_db: 0.0,
                band_gains_db: [0.0; EQ_BAND_COUNT],
            },
        );
        let mut buf_flat = src.clone();
        eq_flat.process_in_place(&mut buf_flat, 2);
        assert_eq!(buf_flat, src);
    }

    #[test]
    fn equalizer_boosts_and_attenuates_target_band() {
        let mut gains_boost = [0.0; EQ_BAND_COUNT];
        gains_boost[5] = 12.0; // 1000 Hz
        let mut eq_boost = GraphicEqualizer::new(
            48_000,
            2,
            EqualizerParams {
                enabled: true,
                preamp_db: 0.0,
                band_gains_db: gains_boost,
            },
        );

        let sine_1k = generate_sine_stereo(1000.0, 48_000, 9600, 0.1);
        let in_rms = rms(&sine_1k[4800..]);
        let mut boosted = sine_1k.clone();
        eq_boost.process_in_place(&mut boosted, 2);
        let boosted_rms = rms(&boosted[4800..]);
        let boost_db = 20.0 * (boosted_rms / in_rms).log10();
        assert!(boost_db > 8.0, "expected > +8 dB boost at 1kHz, got {boost_db:.2} dB");

        // 64 Hz should remain largely unaffected
        eq_boost.reset();
        let sine_64 = generate_sine_stereo(64.0, 48_000, 9600, 0.1);
        let in_64_rms = rms(&sine_64[4800..]);
        let mut untouched = sine_64;
        eq_boost.process_in_place(&mut untouched, 2);
        let out_64_rms = rms(&untouched[4800..]);
        let delta_64_db = 20.0 * (out_64_rms / in_64_rms).log10();
        assert!(delta_64_db.abs() < 1.5, "expected 64 Hz within +-1.5 dB, got {delta_64_db:.2} dB");

        // Attenuate -12 dB at 1 kHz
        let mut gains_cut = [0.0; EQ_BAND_COUNT];
        gains_cut[5] = -12.0;
        let mut eq_cut = GraphicEqualizer::new(
            48_000,
            2,
            EqualizerParams {
                enabled: true,
                preamp_db: 0.0,
                band_gains_db: gains_cut,
            },
        );
        let mut cut = sine_1k;
        eq_cut.process_in_place(&mut cut, 2);
        let cut_rms = rms(&cut[4800..]);
        let cut_db = 20.0 * (cut_rms / in_rms).log10();
        assert!(cut_db < -8.0, "expected < -8 dB cut at 1kHz, got {cut_db:.2} dB");
    }

    #[test]
    fn equalizer_handles_live_param_updates_and_non_finite_samples() {
        let mut eq = GraphicEqualizer::new(48_000, 2, EqualizerParams::default());
        let mut buf = vec![f32::NAN, f32::INFINITY, -0.5, 0.5];
        eq.set_params(EqualizerParams {
            enabled: true,
            preamp_db: 99.0,
            band_gains_db: [24.0; EQ_BAND_COUNT],
        });
        eq.process_in_place(&mut buf, 2);
        assert!(buf.iter().all(|s| s.is_finite()));
    }
}
