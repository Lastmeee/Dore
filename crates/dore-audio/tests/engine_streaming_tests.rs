#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Stage C1 integration tests for `dore-audio`:
//! - Headless `AudioEngineHandle` playback, seeking, output-synchronized progress, and 32-band FFT spectrum
//! - Gapless transition with `PrepareNext`
//! - Encrypted `encraw` HTTP Range streaming via `ChunkStore` (encrypted at rest on disk!) + mid-stream `403` re-resolve
//! - HLS `.m3u8` multi-segment streaming, `#EXTINF` seek, and `403` manifest re-resolve

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use dore_audio::{
    AudioEngineConfig, AudioEngineHandle, AudioEvent, AudioInputSource, ChunkStore,
    ChunkStoreConfig, HlsAudioStream, ProgressiveStreamSession, StreamReResolver, TrackLoadRequest,
    build_progressive_stream_key, decrypt_aes128_ctr_at_offset,
};
use dore_domain::{
    AudioCodec, ContainerHint, Loudness, ProviderError, ResolvedStream, StreamEncryption,
    StreamSource, TrackUri,
};
use dore_net::{NetClient, NetClientConfig};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const FIXTURE_MP3: &[u8] = include_bytes!("../../../fixtures/audio/tone.mp3");
const FIXTURE_FLAC: &[u8] = include_bytes!("../../../fixtures/audio/tone.flac");
const FIXTURE_OPUS: &[u8] = include_bytes!("../../../fixtures/audio/tone.opus");

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_engine_plays_tracks_gaplessly_and_produces_live_fft_spectrum() {
    let net = NetClient::new(NetClientConfig::default()).unwrap();
    let rt = tokio::runtime::Handle::current();

    let (engine, mut events) = AudioEngineHandle::spawn(
        AudioEngineConfig {
            headless: true,
            initial_volume: 0.9,
            normalization_enabled: true,
            crossfade_ms: 0,
            ..AudioEngineConfig::default()
        },
        net,
        rt,
        None,
    )
    .unwrap();

    let uri_a = TrackUri::yandex("track-a").unwrap();
    let uri_b = TrackUri::soundcloud("track-b").unwrap();

    // Load 44.1 kHz FLAC (resampled to 48 kHz headless sink via rubato!)
    engine.load_and_play(
        TrackLoadRequest {
            track_uri: uri_a.clone(),
            source: AudioInputSource::LocalBytes {
                bytes: Bytes::from_static(FIXTURE_FLAC),
                container_hint: Some(ContainerHint::Flac),
                extension_hint: Some("flac".to_owned()),
            },
            duration_hint: Some(Duration::from_secs(1)),
            loudness: Some(Loudness {
                integrated_lufs: -14.0,
                true_peak_db: Some(-1.0),
            }),
        },
        false,
        Duration::ZERO,
    );

    // Pre-prepare 48 kHz Ogg Opus track B for gapless transition!
    engine.prepare_next(TrackLoadRequest {
        track_uri: uri_b.clone(),
        source: AudioInputSource::LocalBytes {
            bytes: Bytes::from_static(FIXTURE_OPUS),
            container_hint: Some(ContainerHint::Ogg),
            extension_hint: Some("opus".to_owned()),
        },
        duration_hint: Some(Duration::from_secs(1)),
        loudness: None,
    });

    let mut spectrum_rx = engine.subscribe_spectrum();
    let mut saw_active_spectrum = false;
    let mut saw_gapless_a_to_b = false;
    let mut saw_b_finished = false;
    let mut b_measured_lufs = None;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline && !saw_b_finished {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => break,
            ev = events.recv() => {
                match ev {
                    Some(AudioEvent::TrackFinished { track_uri, transitioned_to_next, measured_lufs, .. }) => {
                        if track_uri == uri_a && transitioned_to_next.as_ref() == Some(&uri_b) {
                            saw_gapless_a_to_b = true;
                        } else if track_uri == uri_b {
                            saw_b_finished = true;
                            b_measured_lufs = measured_lufs;
                        }
                    }
                    Some(AudioEvent::TrackError { error, .. }) => {
                        panic!("unexpected track error: {error}");
                    }
                    _ => {}
                }
            }
            changed = spectrum_rx.changed() => {
                if changed.is_ok() {
                    let snap = *spectrum_rx.borrow_and_update();
                    if snap.is_active && snap.bins.iter().any(|&v| v > 0.02) {
                        saw_active_spectrum = true;
                    }
                }
            }
        }
    }

    assert!(saw_gapless_a_to_b, "expected gapless transition from A -> B");
    assert!(saw_b_finished, "expected track B to finish cleanly");
    assert!(
        saw_active_spectrum,
        "expected live 32-band FFT spectrum activity from tap buffer"
    );
    assert!(
        b_measured_lufs.is_some(),
        "expected integrated LUFS measurement for unmeasured SoundCloud track"
    );
}

struct RotatingUrlReResolver {
    fresh_url: String,
    encryption: Option<StreamEncryption>,
    calls: Arc<AtomicUsize>,
    is_hls: bool,
}

#[async_trait]
impl StreamReResolver for RotatingUrlReResolver {
    async fn re_resolve(&self, _track_uri: &TrackUri) -> Result<ResolvedStream, ProviderError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        let source = if self.is_hls {
            StreamSource::Hls {
                manifest_url: self.fresh_url.clone(),
                container: ContainerHint::Mp3,
            }
        } else {
            StreamSource::Progressive {
                url: self.fresh_url.clone(),
                encryption: self.encryption.clone(),
                container: ContainerHint::Flac,
                content_length: None,
            }
        };
        Ok(ResolvedStream {
            source,
            codec: if self.is_hls {
                AudioCodec::Mp3
            } else {
                AudioCodec::Flac
            },
            bitrate_kbps: if self.is_hls { Some(128) } else { None },
            expires_at: None,
            loudness: None,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progressive_fetcher_reresolves_on_403_and_caches_encrypted_bytes_on_disk() {
    let key = [0x5Au8; 16];
    let iv = [0u8; 16];

    let mut encrypted = FIXTURE_FLAC.to_vec();
    decrypt_aes128_ctr_at_offset(&key, &iv, 0, &mut encrypted);
    let payload = Arc::new(encrypted);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let payload_srv = Arc::clone(&payload);

    // Server returns 403 Forbidden for `/expired`, and serves `206 Partial Content` for `/fresh`!
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let data = Arc::clone(&payload_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_text.lines().next().unwrap_or("");

                if first_line.contains("/expired") {
                    let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 7\r\nConnection: close\r\n\r\nexpired";
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    return;
                }

                let total = data.len();
                let range_hdr = req_text.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.eq_ignore_ascii_case("range") {
                        Some(v.trim().to_owned())
                    } else {
                        None
                    }
                });

                let (status, slice, extra) = if let Some(raw) = range_hdr
                    && let Some(spec) = raw.strip_prefix("bytes=")
                    && let Some((s_str, e_str)) = spec.split_once('-')
                {
                    let start = s_str.parse::<usize>().unwrap_or(0).min(total - 1);
                    let end = e_str.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                    (
                        "206 Partial Content",
                        &data[start..=end],
                        format!("Content-Range: bytes {start}-{end}/{total}\r\n"),
                    )
                } else {
                    ("200 OK", &data[..], String::new())
                };

                let header = format!(
                    "HTTP/1.1 {status}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                    slice.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(slice).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let store = ChunkStore::new(ChunkStoreConfig {
        disk_dir: Some(tmp.path().to_path_buf()),
        ..ChunkStoreConfig::default()
    });
    let net = NetClient::new(NetClientConfig::default()).unwrap();
    let rt = tokio::runtime::Handle::current();

    let re_resolve_calls = Arc::new(AtomicUsize::new(0));
    let encryption = Some(StreamEncryption::Aes128Ctr { key, iv });
    let resolver: Arc<dyn StreamReResolver> = Arc::new(RotatingUrlReResolver {
        fresh_url: format!("http://{addr}/fresh"),
        encryption: encryption.clone(),
        calls: Arc::clone(&re_resolve_calls),
        is_hls: false,
    });

    let uri = TrackUri::yandex("enc-403-test").unwrap();
    let initial_resolved = ResolvedStream {
        source: StreamSource::Progressive {
            url: format!("http://{addr}/expired"),
            encryption: encryption.clone(),
            container: ContainerHint::Flac,
            content_length: None,
        },
        codec: AudioCodec::Flac,
        bitrate_kbps: None,
        expires_at: None,
        loudness: None,
    };

    let stream_key = build_progressive_stream_key(&uri, &initial_resolved);
    let store_bg = store.clone();
    let decoded_samples = tokio::task::spawn_blocking(move || {
        let mut session = ProgressiveStreamSession::open(
            net,
            rt,
            store_bg,
            uri,
            initial_resolved,
            resolver,
        )
        .unwrap();
        assert_eq!(session.re_resolve_count(), 1);

        let mut dec = dore_audio::AudioDecoderSession::open(
            Box::new(session.create_media_source()),
            Some(ContainerHint::Flac),
            Some("flac"),
        )
        .unwrap();

        let mut pcm = Vec::new();
        let mut total = 0usize;
        while dec.next_pcm_f32(&mut pcm).unwrap() {
            total += pcm.len();
        }
        session.close();
        total
    })
    .await
    .unwrap();

    assert!(decoded_samples > 44_100);
    assert_eq!(re_resolve_calls.load(Ordering::Acquire), 1);

    // Verify chunk 0 stored on disk is STILL ENCRYPTED (never plaintext `fLaC` header!)
    let disk_path = store.disk_chunk_path(&stream_key, 0).unwrap();
    let disk_bytes = std::fs::read(&disk_path).unwrap();
    assert_ne!(&disk_bytes[..4], b"fLaC", "encrypted stream must remain encrypted on disk!");
    assert_eq!(&disk_bytes[..], &payload[..disk_bytes.len()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hls_stream_decodes_seeks_and_reresolves_expired_segments() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // Serve 2-segment MP3 HLS playlist; `/expired.m3u8` returns segment 1 pointing to `/seg1-expired.mp3` (403)
    // and `/fresh.m3u8` returns valid `/seg0.mp3` + `/seg1.mp3`!
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_text.lines().next().unwrap_or("");

                let (status, body): (&str, Vec<u8>) = if first_line.contains("/expired.m3u8") {
                    let m3u8 = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\n/seg0.mp3\n#EXTINF:1.0,\n/seg1-expired.mp3\n#EXT-X-ENDLIST\n";
                    ("200 OK", m3u8.as_bytes().to_vec())
                } else if first_line.contains("/fresh.m3u8") {
                    let m3u8 = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.0,\n/seg0.mp3\n#EXTINF:1.0,\n/seg1.mp3\n#EXT-X-ENDLIST\n";
                    ("200 OK", m3u8.as_bytes().to_vec())
                } else if first_line.contains("/seg1-expired.mp3") {
                    ("403 Forbidden", b"expired".to_vec())
                } else {
                    ("200 OK", FIXTURE_MP3.to_vec())
                };

                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let store = ChunkStore::new(ChunkStoreConfig::default());
    let net = NetClient::new(NetClientConfig::default()).unwrap();
    let rt = tokio::runtime::Handle::current();
    let calls = Arc::new(AtomicUsize::new(0));

    let resolver: Arc<dyn StreamReResolver> = Arc::new(RotatingUrlReResolver {
        fresh_url: format!("http://{addr}/fresh.m3u8"),
        encryption: None,
        calls: Arc::clone(&calls),
        is_hls: true,
    });

    let uri = TrackUri::soundcloud("hls-403-test").unwrap();
    let resolved = ResolvedStream {
        source: StreamSource::Hls {
            manifest_url: format!("http://{addr}/expired.m3u8"),
            container: ContainerHint::Mp3,
        },
        codec: AudioCodec::Mp3,
        bitrate_kbps: Some(128),
        expires_at: None,
        loudness: None,
    };

    let (total_samples, re_resolves) = tokio::task::spawn_blocking(move || {
        let mut hls = HlsAudioStream::open(net, rt, store, uri, resolved, resolver).unwrap();
        let mut pcm = Vec::new();
        let mut count = 0usize;
        // Decode through segment 0 -> hits 403 on segment 1 -> re-resolves manifest -> decodes segment 1!
        while hls.next_pcm_f32(&mut pcm).unwrap() {
            count += pcm.len();
        }
        // Also verify seeking directly into segment 1 via `#EXTINF` map!
        let pos = hls.seek(Duration::from_millis(1_250)).unwrap();
        assert_eq!(pos, Duration::from_millis(1_250));
        assert!(hls.next_pcm_f32(&mut pcm).unwrap());
        (count, hls.re_resolve_count())
    })
    .await
    .unwrap();

    assert!(total_samples > 88_200, "expected ~2s of stereo PCM across both HLS segments");
    assert_eq!(re_resolves, 1);
    assert_eq!(calls.load(Ordering::Acquire), 1);
}
