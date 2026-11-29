#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Stage A7 real-format audio verification suite:
//! - MP3 (`tone.mp3`), AAC-LC MP4 (`tone.m4a`), native FLAC (`tone.flac`)
//! - 🔬 `flac-mp4` (`tone_flac.mp4`) in `symphonia 0.6` (`isomp4` + `flac`)
//! - 🔬 Statically linked `libopus` (`symphonia-adapter-libopus` + `opusic-sys`) on Ogg Opus (`tone.opus`)
//! - Live seekable HTTP Range streaming (`206 Partial Content`) with transparent AES-128-CTR (`encraw`) decryption

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use aes::Aes128;
use cipher::{KeyIvInit, StreamCipher};
use ctr::Ctr128BE;
use dore_audio::{AudioDecoderSession, HttpRangeMediaSource};
use dore_domain::{ContainerHint, ProviderKind, StreamEncryption};
use dore_net::{NetClient, NetClientConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const FIXTURE_MP3: &[u8] = include_bytes!("../../../fixtures/audio/tone.mp3");
const FIXTURE_M4A: &[u8] = include_bytes!("../../../fixtures/audio/tone.m4a");
const FIXTURE_FLAC: &[u8] = include_bytes!("../../../fixtures/audio/tone.flac");
const FIXTURE_FLAC_MP4: &[u8] = include_bytes!("../../../fixtures/audio/tone_flac.mp4");
const FIXTURE_OPUS: &[u8] = include_bytes!("../../../fixtures/audio/tone.opus");

fn decode_all_and_verify_tone(
    bytes: &'static [u8],
    hint: ContainerHint,
    ext: &str,
    expected_rate: u32,
) -> (String, String, usize, f32) {
    let mut session =
        AudioDecoderSession::open(Box::new(Cursor::new(bytes)), Some(hint), Some(ext)).unwrap();

    let info = session.info().clone();
    assert_eq!(info.sample_rate, expected_rate);
    assert_eq!(info.channels, 2);

    let mut pcm = Vec::new();
    let mut total_samples = 0usize;
    let mut peak = 0.0f32;

    while session.next_pcm_f32(&mut pcm).unwrap() {
        total_samples += pcm.len();
        for &s in &pcm {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
        }
    }

    assert!(
        total_samples > (expected_rate as usize),
        "expected >0.5s of stereo PCM for {ext}, got {total_samples} samples"
    );
    // ffmpeg's default `sine` filter generates -18 dBFS (0.125 peak), ~0.0883 after -ac 2 pan law
    assert!(
        peak > 0.05,
        "decoded PCM for {ext} was unexpectedly silent (peak={peak})"
    );

    // Also verify mid-stream seeking to 0.5s on a fresh session (note: symphonia-format-isomp4 0.6.1
    // clears its pending atom on EOF, so post-EOF replay opens a fresh FormatReader + seeks).
    let mut seek_session =
        AudioDecoderSession::open(Box::new(Cursor::new(bytes)), Some(hint), Some(ext)).unwrap();
    assert!(seek_session.next_pcm_f32(&mut pcm).unwrap());
    let actual_seek = seek_session.seek(Duration::from_millis(500)).unwrap();
    assert!(
        actual_seek <= Duration::from_millis(750),
        "unexpected seek target for {ext}: {actual_seek:?}"
    );
    let mut after_seek_samples = 0usize;
    let mut after_seek_peak = 0.0f32;
    while seek_session.next_pcm_f32(&mut pcm).unwrap() {
        after_seek_samples += pcm.len();
        for &s in &pcm {
            after_seek_peak = after_seek_peak.max(s.abs());
        }
    }
    assert!(
        after_seek_samples > 4_000,
        "too few samples after seek for {ext}"
    );
    assert!(after_seek_peak > 0.05, "silent audio after seek for {ext}");

    (info.format_name, info.decoder_name, total_samples, peak)
}

#[test]
fn decodes_and_seeks_mp3_aac_and_native_flac() {
    let (mp3_fmt, mp3_dec, mp3_n, _) =
        decode_all_and_verify_tone(FIXTURE_MP3, ContainerHint::Mp3, "mp3", 44_100);
    println!("MP3 OK: format={mp3_fmt}, decoder={mp3_dec}, samples={mp3_n}");

    let (aac_fmt, aac_dec, aac_n, _) =
        decode_all_and_verify_tone(FIXTURE_M4A, ContainerHint::Mp4, "m4a", 44_100);
    println!("AAC-LC MP4 OK: format={aac_fmt}, decoder={aac_dec}, samples={aac_n}");

    let (flac_fmt, flac_dec, flac_n, _) =
        decode_all_and_verify_tone(FIXTURE_FLAC, ContainerHint::Flac, "flac", 44_100);
    println!("FLAC OK: format={flac_fmt}, decoder={flac_dec}, samples={flac_n}");
}

#[test]
fn verifies_flac_mp4_in_symphonia_0_6() {
    let (fmt, dec, samples, peak) =
        decode_all_and_verify_tone(FIXTURE_FLAC_MP4, ContainerHint::Mp4, "mp4", 44_100);
    println!(
        "flac-mp4 VERIFIED YES: format={fmt}, decoder={dec}, samples={samples}, peak={peak:.3}"
    );
    assert_eq!(fmt, "isomp4");
    assert_eq!(dec, "flac");
}

#[test]
fn verifies_static_libopus_decoding_and_seeking_on_ogg_opus() {
    let (fmt, dec, samples, peak) =
        decode_all_and_verify_tone(FIXTURE_OPUS, ContainerHint::Ogg, "opus", 48_000);
    println!(
        "Ogg Opus (static libopus) VERIFIED YES: format={fmt}, decoder={dec}, samples={samples}, peak={peak:.3}"
    );
    assert_eq!(fmt, "ogg");
    assert!(dec.contains("opus"), "expected libopus decoder, got {dec}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_and_seeks_encrypted_encraw_flac_over_http_range() {
    let key = [0x42u8; 16];
    let iv = [0u8; 16];

    // Encrypt the real FLAC audio fixture with Yandex-style AES-128-CTR (`encraw`)
    let mut encrypted_flac = FIXTURE_FLAC.to_vec();
    let mut cipher = Ctr128BE::<Aes128>::new((&key).into(), (&iv).into());
    cipher.apply_keystream(&mut encrypted_flac);
    let payload = Arc::new(encrypted_flac);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let payload_srv = Arc::clone(&payload);

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let data = Arc::clone(&payload_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let total = data.len();

                let range_hdr = req_text.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.eq_ignore_ascii_case("range") {
                        Some(v.trim().to_owned())
                    } else {
                        None
                    }
                });

                let (status, slice, extra_hdr) = if let Some(raw) = range_hdr
                    && let Some(spec) = raw.strip_prefix("bytes=")
                    && let Some((s_str, e_str)) = spec.split_once('-')
                {
                    let start = s_str
                        .parse::<usize>()
                        .unwrap_or(0)
                        .min(total.saturating_sub(1));
                    let end = e_str
                        .parse::<usize>()
                        .unwrap_or(total.saturating_sub(1))
                        .min(total.saturating_sub(1));
                    (
                        "206 Partial Content",
                        &data[start..=end],
                        format!("Content-Range: bytes {start}-{end}/{total}\r\n"),
                    )
                } else {
                    ("200 OK", &data[..], String::new())
                };

                let header = format!(
                    "HTTP/1.1 {status}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n{extra_hdr}Connection: close\r\n\r\n",
                    slice.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(slice).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let url = format!("http://{addr}/stream/track.encraw.flac");
    let net = NetClient::new(NetClientConfig::default()).unwrap();
    let rt_handle = tokio::runtime::Handle::current();

    // Run blocking symphonia demux/decode + HTTP Range seeks on a dedicated blocking thread
    let (frames_before, frames_after_seek) = tokio::task::spawn_blocking(move || {
        let source = HttpRangeMediaSource::open(
            net,
            rt_handle,
            ProviderKind::Yandex,
            url,
            Some(StreamEncryption::Aes128Ctr { key, iv }),
        )
        .unwrap();

        let mut session =
            AudioDecoderSession::open(Box::new(source), Some(ContainerHint::Flac), Some("flac"))
                .unwrap();

        let mut pcm = Vec::new();
        assert!(session.next_pcm_f32(&mut pcm).unwrap());
        let first_batch = pcm.len();
        assert!(first_batch > 0);

        // Seek to 0.6s directly over encrypted HTTP Range stream!
        let actual = session.seek(Duration::from_millis(600)).unwrap();
        assert!(actual >= Duration::from_millis(400));

        let mut after_samples = 0usize;
        let mut peak = 0.0f32;
        while session.next_pcm_f32(&mut pcm).unwrap() {
            after_samples += pcm.len();
            for &s in &pcm {
                peak = peak.max(s.abs());
            }
        }
        assert!(
            peak > 0.05,
            "decrypted HTTP Range audio after seek was silent (peak={peak})"
        );
        (first_batch, after_samples)
    })
    .await
    .unwrap();

    println!(
        "Encrypted HTTP Range streaming + seek VERIFIED: first_batch={frames_before}, after_seek={frames_after_seek}"
    );
    assert!(frames_after_seek > 4_000);
}
