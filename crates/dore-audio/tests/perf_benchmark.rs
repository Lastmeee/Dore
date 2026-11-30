#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Stage D performance verification (`dore_plan.md` Block D):
//! Measures real audio decoding + `rubato` resampling + R128/limiter DSP CPU overhead and
//! 60 Hz 2048-point `rustfft` 32-band `SpectrumAnalyzer` frame latency against frame budgets.

use std::io::Cursor;
use std::time::Instant;

use dore_audio::{AudioDecoderSession, DspResampler, FFT_SIZE, GainAndLimiter, SpectrumAnalyzer};
use dore_domain::ContainerHint;

const FIXTURE_FLAC: &[u8] = include_bytes!("../../../fixtures/audio/tone.flac");
const FIXTURE_OPUS: &[u8] = include_bytes!("../../../fixtures/audio/tone.opus");
const FIXTURE_MP3: &[u8] = include_bytes!("../../../fixtures/audio/tone.mp3");

fn benchmark_codec_pipeline(label: &str, bytes: &'static [u8], hint: ContainerHint) -> (f64, f64) {
    let mut dec = AudioDecoderSession::open(Box::new(Cursor::new(bytes)), Some(hint), None).unwrap();
    let in_rate = dec.info().sample_rate;
    let in_ch = dec.info().channels;
    let out_rate = 48_000u32;
    let out_ch = 2usize;

    let mut resampler = DspResampler::new(in_rate, in_ch, out_rate, out_ch);
    let mut gain = GainAndLimiter::new(0.85, out_rate);
    let mut raw = Vec::with_capacity(8192);
    let mut out = Vec::with_capacity(8192);

    let mut total_out_frames = 0usize;
    let start = Instant::now();
    while dec.next_pcm_f32(&mut raw).unwrap() {
        out.clear();
        resampler.process(&raw, &mut out);
        gain.process_in_place(&mut out, out_ch);
        total_out_frames += out.len() / out_ch;
    }
    out.clear();
    resampler.flush(&mut out);
    gain.process_in_place(&mut out, out_ch);
    total_out_frames += out.len() / out_ch;
    let elapsed = start.elapsed();

    let audio_secs = (total_out_frames as f64) / f64::from(out_rate);
    let cpu_ratio_pct = (elapsed.as_secs_f64() / audio_secs.max(0.001)) * 100.0;
    println!(
        "[perf] {label:<12}: decoded+resampled+DSP {audio_secs:.2}s audio in {:.2} ms ({cpu_ratio_pct:.2}% of 1 core)",
        elapsed.as_secs_f64() * 1_000.0
    );
    (audio_secs, cpu_ratio_pct)
}

#[test]
fn audio_decode_dsp_and_60hz_fft_stay_well_within_realtime_budgets() {
    let (_, flac_pct) = benchmark_codec_pipeline("FLAC->48k", FIXTURE_FLAC, ContainerHint::Flac);
    let (_, mp3_pct) = benchmark_codec_pipeline("MP3->48k", FIXTURE_MP3, ContainerHint::Mp3);
    let (_, opus_pct) = benchmark_codec_pipeline("Opus->48k", FIXTURE_OPUS, ContainerHint::Ogg);

    // Even in unoptimized debug builds, decoding + rubato + DSP must be well under real-time (100%)
    assert!(flac_pct < 50.0, "FLAC pipeline too slow: {flac_pct:.2}%");
    assert!(mp3_pct < 50.0, "MP3 pipeline too slow: {mp3_pct:.2}%");
    assert!(opus_pct < 50.0, "Opus pipeline too slow: {opus_pct:.2}%");

    // Measure 600 consecutive 2048-point FFT frames (10 seconds of 60 Hz visualization)
    let mut analyzer = SpectrumAnalyzer::new(48_000);
    for i in 0..FFT_SIZE {
        let t = (i as f32) / 48_000.0;
        let sample = (2.0 * std::f32::consts::PI * 110.0 * t).sin() * 0.5
            + (2.0 * std::f32::consts::PI * 1_200.0 * t).sin() * 0.3;
        analyzer.push_mono(sample);
    }

    let frames = 600usize;
    let fft_start = Instant::now();
    let mut checksum = 0.0f32;
    for _ in 0..frames {
        let snap = analyzer.compute_frame();
        checksum += snap.bass_energy;
    }
    let fft_elapsed = fft_start.elapsed();
    let avg_us = fft_elapsed.as_secs_f64() * 1_000_000.0 / (frames as f64);
    let cpu_at_60hz_pct = (avg_us / 16_666.7) * 100.0;
    println!(
        "[perf] 60Hz FFT 2048: avg {avg_us:.1} us/frame ({cpu_at_60hz_pct:.2}% of 16.67ms frame budget, sum={checksum:.2})"
    );
    assert!(checksum > 0.0);
    assert!(
        avg_us < 8_000.0,
        "FFT frame latency {avg_us:.1}us exceeded safe real-time margin"
    );
}
