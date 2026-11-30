//! Real-time synchronized 32-band logarithmic FFT spectrum analyzer (`rustfft 6.4`).
//!
//! Consumes actually-output mono samples pushed from the lock-free `cpal` tap ring buffer
//! (architecture section 10.5) so visualization stays phase-locked to speaker output rather than
//! decoded-ahead audio. Automatically suspends FFT computation when the desktop window is hidden.

use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

/// Number of published logarithmic frequency bands (matches `dore_core::SPECTRUM_BAND_COUNT`).
pub const SPECTRUM_BANDS: usize = 32;

/// FFT window size (`2048` samples -> ~42 ms window @ 48 kHz, ~23 Hz bin resolution).
pub const FFT_SIZE: usize = 2048;

/// Published 60 Hz spectrum telemetry snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpectrumSnapshot {
    /// 32 normalized logarithmic frequency bands (`0.0..=1.0`).
    pub bins: [f32; SPECTRUM_BANDS],
    /// Smoothed low-frequency bass energy (`0.0..=1.0`) driving the My Wave orb pulse.
    pub bass_energy: f32,
    /// `true` when playback is active and window is visible.
    pub is_active: bool,
}

impl Default for SpectrumSnapshot {
    fn default() -> Self {
        Self {
            bins: [0.0; SPECTRUM_BANDS],
            bass_energy: 0.0,
            is_active: false,
        }
    }
}

/// Stateful 32-band logarithmic spectrum analyzer with Hann windowing and temporal smoothing.
pub struct SpectrumAnalyzer {
    fft: Arc<dyn Fft<f32>>,
    window: [f32; FFT_SIZE],
    ring: [f32; FFT_SIZE],
    write_cursor: usize,
    fft_buf: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    smoothed_bins: [f32; SPECTRUM_BANDS],
    smoothed_bass: f32,
    sample_rate: u32,
}

impl SpectrumAnalyzer {
    /// Creates a new [`SpectrumAnalyzer`] configured for `sample_rate` Hz.
    #[must_use]
    pub fn new(sample_rate: u32) -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let scratch_len = fft.get_inplace_scratch_len();

        let mut window = [0.0f32; FFT_SIZE];
        let denom = (FFT_SIZE - 1) as f32;
        for (i, w) in window.iter_mut().enumerate() {
            let phase = 2.0 * std::f32::consts::PI * (i as f32) / denom;
            *w = 0.5 * (1.0 - phase.cos());
        }

        Self {
            fft,
            window,
            ring: [0.0; FFT_SIZE],
            write_cursor: 0,
            fft_buf: vec![Complex::new(0.0, 0.0); FFT_SIZE],
            scratch: vec![Complex::new(0.0, 0.0); scratch_len],
            smoothed_bins: [0.0; SPECTRUM_BANDS],
            smoothed_bass: 0.0,
            sample_rate: sample_rate.max(8_000),
        }
    }

    /// Updates the sample rate if the OS output device changed.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        self.sample_rate = sample_rate.max(8_000);
    }

    /// Pushes mono output samples into the sliding FFT analysis ring.
    pub fn push_mono(&mut self, sample: f32) {
        if let Some(slot) = self.ring.get_mut(self.write_cursor) {
            *slot = if sample.is_finite() { sample } else { 0.0 };
        }
        self.write_cursor = (self.write_cursor + 1) % FFT_SIZE;
    }

    /// Smoothly decays all spectrum bands toward zero (used when paused or silent).
    pub fn decay_to_idle(&mut self) -> SpectrumSnapshot {
        let mut any_energy = false;
        for bin in &mut self.smoothed_bins {
            *bin *= 0.80;
            if *bin < 0.004 {
                *bin = 0.0;
            } else {
                any_energy = true;
            }
        }
        self.smoothed_bass *= 0.82;
        if self.smoothed_bass < 0.004 {
            self.smoothed_bass = 0.0;
        }
        SpectrumSnapshot {
            bins: self.smoothed_bins,
            bass_energy: self.smoothed_bass,
            is_active: any_energy,
        }
    }

    /// Computes one 32-band FFT frame from the latest [`FFT_SIZE`] actually-output mono samples.
    pub fn compute_frame(&mut self) -> SpectrumSnapshot {
        // Fill FFT buffer in chronological order starting at `write_cursor`
        for i in 0..FFT_SIZE {
            let idx = (self.write_cursor + i) % FFT_SIZE;
            let s = self.ring.get(idx).copied().unwrap_or(0.0);
            let w = self.window.get(i).copied().unwrap_or(1.0);
            if let Some(slot) = self.fft_buf.get_mut(i) {
                *slot = Complex::new(s * w, 0.0);
            }
        }

        self.fft
            .process_with_scratch(&mut self.fft_buf, &mut self.scratch);

        let nyquist = (self.sample_rate as f32) * 0.5;
        let min_freq: f32 = 30.0;
        let max_freq: f32 = 16_000.0_f32.min(nyquist * 0.95).max(min_freq * 2.0);
        let half_bins = FFT_SIZE / 2;
        let norm_scale = 2.0 / (FFT_SIZE as f32 * 0.5); // compensate Hann window coherent gain

        for band in 0..SPECTRUM_BANDS {
            let t0 = (band as f32) / (SPECTRUM_BANDS as f32);
            let t1 = ((band + 1) as f32) / (SPECTRUM_BANDS as f32);
            let f0 = min_freq * (max_freq / min_freq).powf(t0);
            let f1 = min_freq * (max_freq / min_freq).powf(t1);

            let b0 = ((f0 / nyquist) * (half_bins as f32)).floor() as usize;
            let b1 = ((f1 / nyquist) * (half_bins as f32)).ceil() as usize;
            let lo = b0.clamp(1, half_bins.saturating_sub(1));
            let hi = b1.max(lo.saturating_add(1)).min(half_bins);

            let mut peak_mag = 0.0f32;
            for k in lo..hi {
                if let Some(c) = self.fft_buf.get(k) {
                    let mag = c.norm() * norm_scale;
                    if mag > peak_mag {
                        peak_mag = mag;
                    }
                }
            }

            // Convert amplitude to perceptual dB range [-60 dB .. -2 dB] -> [0.0 .. 1.0]
            let db = 20.0 * peak_mag.max(1e-5).log10();
            let normalized = ((db + 60.0) / 58.0).clamp(0.0, 1.0);

            // Fast attack (0.55), smooth release (0.20)
            if let Some(prev) = self.smoothed_bins.get_mut(band) {
                let alpha = if normalized > *prev { 0.55 } else { 0.20 };
                *prev = *prev + (normalized - *prev) * alpha;
            }
        }

        // Bass energy averages lowest 5 bands (~30..160 Hz)
        let bass_raw: f32 = self.smoothed_bins.iter().take(5).copied().sum::<f32>() / 5.0;
        let bass_alpha = if bass_raw > self.smoothed_bass { 0.45 } else { 0.18 };
        self.smoothed_bass += (bass_raw - self.smoothed_bass) * bass_alpha;

        SpectrumSnapshot {
            bins: self.smoothed_bins,
            bass_energy: self.smoothed_bass.clamp(0.0, 1.0),
            is_active: true,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn fft_analyzer_detects_low_frequency_bass_tone_in_lower_bands() {
        let mut analyzer = SpectrumAnalyzer::new(48_000);
        for i in 0..FFT_SIZE {
            let t = (i as f32) / 48_000.0;
            let bass_sine = (2.0 * std::f32::consts::PI * 80.0 * t).sin() * 0.6;
            analyzer.push_mono(bass_sine);
        }

        let snap = analyzer.compute_frame();
        assert!(snap.is_active);
        let low_peak = snap.bins[0..8].iter().copied().fold(0.0f32, f32::max);
        let high_peak = snap.bins[22..32].iter().copied().fold(0.0f32, f32::max);
        assert!(
            low_peak > 0.3 && low_peak > high_peak * 2.0,
            "expected strong low-band energy (low={low_peak}, high={high_peak})"
        );
        assert!(snap.bass_energy > 0.05);
    }
}
