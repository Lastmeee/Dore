#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Stage D automated audio fault-injection scenarios (`dore_plan.md` Block D):
//! 1. Mid-track internet outage -> offline buffering -> reconnect -> seamless resume (Progressive encraw & HLS)
//! 2. Long pause (1h simulation) -> expired `403` URL + rotated `AES-128-CTR` key -> transparent re-resolve & resume
//! 3. Headphone unplug / output device swap -> preserves exact playback position & finishes cleanly

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use dore_audio::{
    AudioEngineConfig, AudioEngineHandle, AudioEvent, AudioInputSource, CHUNK_SIZE,
    StreamReResolver, TrackLoadRequest, decrypt_aes128_ctr_at_offset,
};
use dore_domain::{
    AudioCodec, ContainerHint, ProviderError, ResolvedStream, StreamEncryption, StreamSource,
    TrackUri,
};
use dore_net::{NetClient, NetClientConfig, RetryConfig};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const FIXTURE_MP3: &[u8] = include_bytes!("../../../fixtures/audio/tone.mp3");
const FIXTURE_FLAC: &[u8] = include_bytes!("../../../fixtures/audio/tone.flac");

/// Strips any leading ID3v2 tag and LAME `Info`/`Xing` header frame from `FIXTURE_MP3` and repeats
/// pure CBR MPEG frames so the stream genuinely spans >= 2 `256 KiB` `ChunkStore` chunks (~12s+).
fn build_multi_chunk_mp3() -> Vec<u8> {
    let raw = if FIXTURE_MP3.len() >= 10 && &FIXTURE_MP3[0..3] == b"ID3" {
        let size = ((usize::from(FIXTURE_MP3[6] & 0x7F)) << 21)
            | ((usize::from(FIXTURE_MP3[7] & 0x7F)) << 14)
            | ((usize::from(FIXTURE_MP3[8] & 0x7F)) << 7)
            | usize::from(FIXTURE_MP3[9] & 0x7F);
        let skip = (10 + size).min(FIXTURE_MP3.len());
        &FIXTURE_MP3[skip..]
    } else {
        FIXTURE_MP3
    };

    // Skip the leading LAME `Info` / `Xing` metadata frame so Symphonia computes true duration
    // across all repeated frames instead of clamping to the single-clip header frame count.
    let without_info =
        if raw.len() > 200 && (raw[..200].windows(4).any(|w| w == b"Info" || w == b"Xing")) {
            raw.windows(3)
                .enumerate()
                .skip(100)
                .find(|(_, w)| w[0] == 0xFF && w[1] == 0xFB && w[2] == raw[2])
                .map_or(raw, |(idx, _)| &raw[idx..])
        } else {
            raw
        };

    // Strip any trailing ID3v1 tag (`TAG` 128 bytes) before repeating frames
    let frames = if without_info.len() > 128
        && &without_info[without_info.len() - 128..without_info.len() - 125] == b"TAG"
    {
        &without_info[..without_info.len() - 128]
    } else {
        without_info
    };

    // Span 3 full 256 KiB chunks (0, 1, 2) so MP3 probe (chunk 0 + tail chunk 2) leaves middle
    // chunk 1 uncached for realistic mid-track outage & post-pause 403/key-rotation tests!
    let target_len = (CHUNK_SIZE as usize) * 2 + 32 * 1024;
    let mut out = Vec::with_capacity(target_len + frames.len());
    while out.len() < target_len {
        out.extend_from_slice(frames);
    }
    out
}

fn fast_test_net_client() -> NetClient {
    NetClient::new(NetClientConfig {
        connect_timeout: Duration::from_secs(2),
        request_timeout: Duration::from_secs(3),
        stream_chunk_timeout: Duration::from_secs(3),
        retry: RetryConfig {
            max_retries: 1,
            base_delay: Duration::from_millis(40),
            max_delay: Duration::from_millis(80),
            jitter_ratio: 0.0,
            ..RetryConfig::default()
        },
        ..NetClientConfig::default()
    })
    .unwrap()
}

fn parse_range_header(req: &str, total_len: usize) -> Option<(usize, usize)> {
    for line in req.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(val) = lower.strip_prefix("range: bytes=") {
            let (s_str, e_str) = val.trim().split_once('-')?;
            let start = s_str.parse::<usize>().ok()?;
            let end = if e_str.is_empty() {
                total_len.saturating_sub(1)
            } else {
                e_str
                    .parse::<usize>()
                    .ok()?
                    .min(total_len.saturating_sub(1))
            };
            if start <= end && start < total_len {
                return Some((start, end));
            }
        }
    }
    None
}

// ============================================================================
// Scenario 1A: Internet cut mid-track -> offline buffering -> reconnect -> resume (Progressive encraw)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn progressive_encraw_survives_mid_track_internet_outage_and_recovers() {
    let plaintext = build_multi_chunk_mp3();
    let total_len = plaintext.len();
    assert!(
        total_len as u64 > CHUNK_SIZE,
        "fixture must span >= 2 ChunkStore chunks"
    );

    let key: [u8; 16] = *b"0123456789abcdef";
    let iv = [0u8; 16];
    let mut encrypted = plaintext.clone();
    decrypt_aes128_ctr_at_offset(&key, &iv, 0, &mut encrypted);
    let payload = Arc::new(encrypted);

    let online = Arc::new(AtomicBool::new(false));
    let chunk1_blocked_count = Arc::new(AtomicUsize::new(0));
    let chunk1_served = Arc::new(AtomicBool::new(false));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_payload = Arc::clone(&payload);
    let srv_online = Arc::clone(&online);
    let srv_blocked = Arc::clone(&chunk1_blocked_count);
    let srv_chunk1_ok = Arc::clone(&chunk1_served);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let data = Arc::clone(&srv_payload);
            let is_online = Arc::clone(&srv_online);
            let blocked = Arc::clone(&srv_blocked);
            let chunk1_ok = Arc::clone(&srv_chunk1_ok);

            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let (start, end) = parse_range_header(&req, data.len())
                    .unwrap_or((0, data.len().saturating_sub(1)));

                let chunk_idx = (start as u64) / CHUNK_SIZE;
                // Simulate cutting internet right before middle chunk 1 (while chunk 0 + tail probe chunk 2 succeeded)
                if chunk_idx == 1 && !is_online.load(Ordering::Acquire) {
                    blocked.fetch_add(1, Ordering::AcqRel);
                    // Abrupt TCP RST / EOF simulating dead internet connection
                    drop(sock);
                    return;
                }
                if chunk_idx == 1 {
                    chunk1_ok.store(true, Ordering::Release);
                }

                let slice = &data[start..=end];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mpeg\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len(),
                    slice.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(slice).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let net = fast_test_net_client();
    let (engine, mut events) = AudioEngineHandle::spawn(
        AudioEngineConfig {
            cache_dir: Some(tmp.path().to_path_buf()),
            headless: true,
            chunk_wait_timeout: Duration::from_secs(15),
            ..AudioEngineConfig::default()
        },
        net,
        tokio::runtime::Handle::current(),
        None,
    )
    .unwrap();

    let uri = TrackUri::yandex("outage-encraw").unwrap();
    let stream = ResolvedStream {
        source: StreamSource::Progressive {
            url: format!("http://{addr}/encraw-track"),
            encryption: Some(StreamEncryption::Aes128Ctr { key, iv }),
            container: ContainerHint::Mp3,
            content_length: Some(total_len as u64),
        },
        codec: AudioCodec::Mp3,
        bitrate_kbps: Some(192),
        expires_at: Some(Utc::now() + chrono::Duration::minutes(10)),
        loudness: None,
    };

    // Start playing from 0; chunk 0 + tail probe succeed so playback begins, while middle chunk 1 hits offline outage!
    engine.load_and_play(
        TrackLoadRequest {
            track_uri: uri.clone(),
            source: AudioInputSource::Resolved(stream),
            duration_hint: None,
            loudness: None,
        },
        false,
        Duration::ZERO,
    );

    // Wait for TrackLoaded so we know the exact multi-chunk duration
    let mut loaded_dur_ms = 0u64;
    let load_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while loaded_dur_ms == 0 && tokio::time::Instant::now() < load_deadline {
        if let Ok(Some(AudioEvent::TrackLoaded { duration_ms, .. })) =
            tokio::time::timeout(Duration::from_millis(100), events.recv()).await
        {
            loaded_dur_ms = duration_ms;
        }
    }
    assert!(
        loaded_dur_ms > 10_000,
        "3-chunk MP3 should report >10s duration, got {loaded_dur_ms}ms"
    );

    // Wait until chunk 1 has failed at least twice while offline
    let wait_offline = tokio::time::Instant::now() + Duration::from_secs(6);
    while chunk1_blocked_count.load(Ordering::Acquire) < 2
        && tokio::time::Instant::now() < wait_offline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        chunk1_blocked_count.load(Ordering::Acquire) >= 2,
        "expected prefetch loop to retry chunk 1 during offline outage"
    );

    // Jump straight into uncached middle chunk 1 (~60% of track) so decoder enters offline buffering!
    let mid_chunk1_ms = loaded_dur_ms * 60 / 100;
    engine.seek(Duration::from_millis(mid_chunk1_ms));

    // Keep internet off briefly while decoder waits in Buffering, then restore connectivity!
    tokio::time::sleep(Duration::from_millis(450)).await;
    online.store(true, Ordering::Release);
    engine.wake_prefetch();

    // Verify chunk 1 downloads, playback resumes smoothly past mid_chunk1_ms, and zero TrackError occurs!
    let mut saw_buffering = false;
    let mut resumed_past_mid = false;
    let mut tel_rx = engine.subscribe_telemetry();
    let resume_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < resume_deadline && !resumed_past_mid {
        tokio::select! {
            ev = events.recv() => {
                match ev {
                    Some(AudioEvent::BufferingChanged(true)) => saw_buffering = true,
                    Some(AudioEvent::TrackError { error, .. }) => {
                        panic!("track must survive transient offline outage without TrackError: {error}");
                    }
                    _ => {}
                }
            }
            changed = tel_rx.changed() => {
                if changed.is_ok() {
                    let tel = *tel_rx.borrow_and_update();
                    if chunk1_served.load(Ordering::Acquire) && tel.position_ms > mid_chunk1_ms + 300 {
                        resumed_past_mid = true;
                    }
                }
            }
        }
    }

    assert!(
        chunk1_served.load(Ordering::Acquire),
        "chunk 1 should be fetched automatically once internet returns"
    );
    assert!(
        resumed_past_mid,
        "track should seamlessly decode & play past chunk 1 after internet reconnects (saw_buffering={saw_buffering})"
    );

    // Now seek near the very end and confirm clean TrackFinished!
    engine.seek(Duration::from_millis(loaded_dur_ms.saturating_sub(800)));
    let mut finished = false;
    let fin_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < fin_deadline && !finished {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(120), events.recv()).await
        {
            match ev {
                AudioEvent::TrackFinished { track_uri, .. } if track_uri == uri => {
                    finished = true;
                }
                AudioEvent::TrackError { error, .. } => {
                    panic!("unexpected TrackError finishing recovered track: {error}");
                }
                _ => {}
            }
        }
    }
    assert!(
        finished,
        "track should seamlessly finish playing after internet reconnects"
    );
    server.abort();
}

// ============================================================================
// Scenario 1B: Internet cut mid-track -> reconnect -> resume (HLS SoundCloud)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hls_stream_survives_mid_track_internet_outage_and_recovers() {
    let online = Arc::new(AtomicBool::new(true));
    let seg1_dropped = Arc::new(AtomicUsize::new(0));
    let seg1_served = Arc::new(AtomicBool::new(false));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_online = Arc::clone(&online);
    let srv_dropped = Arc::clone(&seg1_dropped);
    let srv_served = Arc::clone(&seg1_served);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let is_online = Arc::clone(&srv_online);
            let dropped = Arc::clone(&srv_dropped);
            let served = Arc::clone(&srv_served);

            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                if path == "/manifest.m3u8" {
                    let body = format!(
                        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.5,\nhttp://{addr}/seg0.mp3\n#EXTINF:1.5,\nhttp://{addr}/seg1.mp3\n#EXT-X-ENDLIST\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }

                if path == "/seg0.mp3" {
                    // Cut internet right after serving segment 0!
                    is_online.store(false, Ordering::Release);
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        FIXTURE_MP3.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(FIXTURE_MP3).await;
                    return;
                }

                if path == "/seg1.mp3" {
                    if !is_online.load(Ordering::Acquire) {
                        dropped.fetch_add(1, Ordering::AcqRel);
                        drop(sock);
                        return;
                    }
                    served.store(true, Ordering::Release);
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        FIXTURE_MP3.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(FIXTURE_MP3).await;
                }
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let net = fast_test_net_client();
    let (engine, mut events) = AudioEngineHandle::spawn(
        AudioEngineConfig {
            cache_dir: Some(tmp.path().to_path_buf()),
            headless: true,
            chunk_wait_timeout: Duration::from_secs(12),
            ..AudioEngineConfig::default()
        },
        net,
        tokio::runtime::Handle::current(),
        None,
    )
    .unwrap();

    let uri = TrackUri::soundcloud("hls-outage").unwrap();
    engine.load_and_play(
        TrackLoadRequest {
            track_uri: uri.clone(),
            source: AudioInputSource::Resolved(ResolvedStream {
                source: StreamSource::Hls {
                    manifest_url: format!("http://{addr}/manifest.m3u8"),
                    container: ContainerHint::Mp3,
                },
                codec: AudioCodec::Mp3,
                bitrate_kbps: Some(128),
                expires_at: Some(Utc::now() + chrono::Duration::minutes(10)),
                loudness: None,
            }),
            duration_hint: Some(Duration::from_secs(3)),
            loudness: None,
        },
        false,
        Duration::ZERO,
    );

    // Wait until seg1 experiences offline drop, then reconnect internet!
    let drop_wait = tokio::time::Instant::now() + Duration::from_secs(6);
    while seg1_dropped.load(Ordering::Acquire) < 1 && tokio::time::Instant::now() < drop_wait {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        seg1_dropped.load(Ordering::Acquire) >= 1,
        "seg1 should encounter offline connection drop"
    );

    tokio::time::sleep(Duration::from_millis(400)).await;
    online.store(true, Ordering::Release);

    let mut finished = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && !finished {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(150), events.recv()).await
        {
            match ev {
                AudioEvent::TrackFinished { track_uri, .. } if track_uri == uri => {
                    finished = true;
                }
                AudioEvent::TrackError { error, .. } => {
                    panic!("HLS track must recover from brief internet outage: {error}");
                }
                _ => {}
            }
        }
    }

    assert!(seg1_served.load(Ordering::Acquire));
    assert!(finished, "HLS stream should finish cleanly after reconnect");
    server.abort();
}

// ============================================================================
// Scenario 3: Long pause (1h simulation) -> 403 expired URL + rotated AES-128-CTR key -> resume
// ============================================================================

struct RotatingKeyReResolver {
    v2_url: String,
    key_v2: [u8; 16],
    iv: [u8; 16],
    total_len: u64,
    calls: AtomicUsize,
}

#[async_trait]
impl StreamReResolver for RotatingKeyReResolver {
    async fn re_resolve(&self, _track_uri: &TrackUri) -> Result<ResolvedStream, ProviderError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(ResolvedStream {
            source: StreamSource::Progressive {
                url: self.v2_url.clone(),
                encryption: Some(StreamEncryption::Aes128Ctr {
                    key: self.key_v2,
                    iv: self.iv,
                }),
                container: ContainerHint::Mp3,
                content_length: Some(self.total_len),
            },
            codec: AudioCodec::Mp3,
            bitrate_kbps: Some(192),
            expires_at: Some(Utc::now() + chrono::Duration::minutes(30)),
            loudness: None,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn long_pause_recovers_from_403_expired_url_and_rotated_aes_ctr_key() {
    let plaintext = build_multi_chunk_mp3();
    let total_len = plaintext.len();

    let key_v1: [u8; 16] = *b"1111111111111111";
    let key_v2: [u8; 16] = *b"9999999999999999";
    let iv = [0u8; 16];

    let mut enc_v1 = plaintext.clone();
    decrypt_aes128_ctr_at_offset(&key_v1, &iv, 0, &mut enc_v1);
    let mut enc_v2 = plaintext.clone();
    decrypt_aes128_ctr_at_offset(&key_v2, &iv, 0, &mut enc_v2);

    let data_v1 = Arc::new(enc_v1);
    let data_v2 = Arc::new(enc_v2);
    let v1_expired = Arc::new(AtomicBool::new(false));
    let v2_served = Arc::new(AtomicBool::new(false));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_v1 = Arc::clone(&data_v1);
    let srv_v2 = Arc::clone(&data_v2);
    let srv_exp = Arc::clone(&v1_expired);
    let srv_v2_ok = Arc::clone(&v2_served);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let d1 = Arc::clone(&srv_v1);
            let d2 = Arc::clone(&srv_v2);
            let exp = Arc::clone(&srv_exp);
            let v2_ok = Arc::clone(&srv_v2_ok);

            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                if path == "/v1" && exp.load(Ordering::Acquire) {
                    let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 7\r\nConnection: close\r\n\r\nexpired";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }

                let data = if path == "/v2" {
                    v2_ok.store(true, Ordering::Release);
                    &d2
                } else {
                    &d1
                };
                let (start, end) = parse_range_header(&req, data.len())
                    .unwrap_or((0, data.len().saturating_sub(1)));

                // Immediately after serving chunk 0 of v1, simulate a 1-hour pause by expiring v1!
                if path == "/v1" && start == 0 {
                    exp.store(true, Ordering::Release);
                }

                let slice = &data[start..=end];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mpeg\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len(),
                    slice.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(slice).await;
            });
        }
    });

    let re_resolver = Arc::new(RotatingKeyReResolver {
        v2_url: format!("http://{addr}/v2"),
        key_v2,
        iv,
        total_len: total_len as u64,
        calls: AtomicUsize::new(0),
    });

    let tmp = TempDir::new().unwrap();
    let net = fast_test_net_client();
    let (engine, mut events) = AudioEngineHandle::spawn(
        AudioEngineConfig {
            cache_dir: Some(tmp.path().to_path_buf()),
            headless: true,
            ..AudioEngineConfig::default()
        },
        net,
        tokio::runtime::Handle::current(),
        Some(re_resolver.clone()),
    )
    .unwrap();

    let uri = TrackUri::yandex("long-pause-encraw").unwrap();
    // Start paused (simulating pause right after opening), with `/v1` expiring after chunk 0!
    engine.load_and_play(
        TrackLoadRequest {
            track_uri: uri.clone(),
            source: AudioInputSource::Resolved(ResolvedStream {
                source: StreamSource::Progressive {
                    url: format!("http://{addr}/v1"),
                    encryption: Some(StreamEncryption::Aes128Ctr { key: key_v1, iv }),
                    container: ContainerHint::Mp3,
                    content_length: Some(total_len as u64),
                },
                codec: AudioCodec::Mp3,
                bitrate_kbps: Some(192),
                expires_at: None, // force reactive 403 re-resolve + key rotation!
                loudness: None,
            }),
            duration_hint: None,
            loudness: None,
        },
        true,
        Duration::ZERO,
    );

    // Wait for TrackLoaded while paused
    let mut loaded_dur_ms = 0u64;
    let load_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while loaded_dur_ms == 0 && tokio::time::Instant::now() < load_deadline {
        if let Ok(Some(AudioEvent::TrackLoaded { duration_ms, .. })) =
            tokio::time::timeout(Duration::from_millis(150), events.recv()).await
        {
            loaded_dur_ms = duration_ms;
        }
    }
    assert!(loaded_dur_ms > 2_000);

    // Simulate returning from a 1-hour pause: seek near the end (into chunk 1, requiring v2 + rotated key!) and resume
    engine.seek(Duration::from_millis(loaded_dur_ms.saturating_sub(1_200)));
    engine.play();

    let mut finished = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && !finished {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(150), events.recv()).await
        {
            match ev {
                AudioEvent::TrackFinished { track_uri, .. } if track_uri == uri => {
                    finished = true;
                }
                AudioEvent::TrackError { error, .. } => {
                    panic!("long pause resume failed with TrackError: {error}");
                }
                _ => {}
            }
        }
    }

    assert!(
        re_resolver.calls.load(Ordering::Acquire) >= 1,
        "expired 403 URL must trigger StreamReResolver"
    );
    assert!(v2_served.load(Ordering::Acquire));
    assert!(
        finished,
        "track should resume cleanly with rotated AES-128-CTR key and reach EOF"
    );
    server.abort();
}

// ============================================================================
// Scenario 4: Unplug headphones / output device hot-swap preserves playback position
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_device_swap_preserves_playback_position_and_finishes_cleanly() {
    let net = fast_test_net_client();
    let (engine, mut events) = AudioEngineHandle::spawn(
        AudioEngineConfig {
            headless: true,
            ..AudioEngineConfig::default()
        },
        net,
        tokio::runtime::Handle::current(),
        None,
    )
    .unwrap();

    let uri = TrackUri::yandex("device-swap-flac").unwrap();
    engine.load_and_play(
        TrackLoadRequest {
            track_uri: uri.clone(),
            source: AudioInputSource::LocalBytes {
                bytes: Bytes::from_static(FIXTURE_FLAC),
                container_hint: Some(ContainerHint::Flac),
                extension_hint: Some("flac".to_owned()),
            },
            duration_hint: Some(Duration::from_secs(2)),
            loudness: None,
        },
        false,
        Duration::ZERO,
    );

    // Wait until playback has genuinely advanced past 350 ms
    let mut tel_rx = engine.subscribe_telemetry();
    let advance_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tel_rx.borrow().position_ms < 350 && tokio::time::Instant::now() < advance_deadline {
        let _ = tokio::time::timeout(Duration::from_millis(100), tel_rx.changed()).await;
    }
    let pos_before_swap = tel_rx.borrow().position_ms;
    assert!(
        pos_before_swap >= 350,
        "expected playback to advance before device swap, got {pos_before_swap}ms"
    );

    // Trigger hot-swap / output reopen (same pipeline executed on headphone unplug/change)
    engine.reopen_output_device();

    let mut saw_device_changed = false;
    let mut finished = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline && (!saw_device_changed || !finished) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(120), events.recv()).await
        {
            match ev {
                AudioEvent::OutputDeviceChanged { device_name } => {
                    assert!(!device_name.is_empty());
                    saw_device_changed = true;
                    // Verify position did NOT reset back to 0 ms after device reopen
                    let pos_after = engine.subscribe_telemetry().borrow().position_ms;
                    assert!(
                        pos_after + 150 >= pos_before_swap,
                        "device swap should preserve position (before={pos_before_swap}ms, after={pos_after}ms)"
                    );
                }
                AudioEvent::TrackFinished { track_uri, .. } if track_uri == uri => {
                    finished = true;
                }
                AudioEvent::TrackError { error, .. } => {
                    panic!("device swap should not produce TrackError: {error}");
                }
                _ => {}
            }
        }
    }

    assert!(saw_device_changed, "expected OutputDeviceChanged event");
    assert!(
        finished,
        "track should play seamlessly to EOF after device swap"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hls_manifest_retries_transient_failure_without_opening_circuit_breaker() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let manifest_hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&manifest_hits);

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_ref);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let req = String::from_utf8_lossy(&buf);
                let req_line = req.lines().next().unwrap_or_default();

                if req_line.starts_with("GET /playlist.m3u8") {
                    let hit = hits.fetch_add(1, Ordering::SeqCst);
                    if hit == 0 {
                        let resp = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 7\r\nConnection: close\r\n\r\nbad cdn";
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else {
                        let m3u8 = format!(
                            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nhttp://{addr}/seg0.mp3\n#EXT-X-ENDLIST\n"
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{m3u8}",
                            m3u8.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    }
                } else if req_line.starts_with("GET /seg0.mp3") {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        FIXTURE_MP3.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.write_all(FIXTURE_MP3).await;
                } else {
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
                let _ = socket.shutdown().await;
            });
        }
    });

    let mut net_cfg = NetClientConfig {
        retry: RetryConfig {
            max_retries: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    net_cfg.circuit_breaker.failure_threshold = 1;
    let net = NetClient::new(net_cfg).unwrap();

    let store = dore_audio::ChunkStore::new(dore_audio::ChunkStoreConfig {
        ram_limit_bytes: 2 * 1024 * 1024,
        disk_limit_bytes: 0,
        disk_dir: None,
    });

    let track_uri = TrackUri::soundcloud("hls-retry-test").unwrap();
    let resolved = ResolvedStream {
        source: StreamSource::Hls {
            manifest_url: format!("http://{addr}/playlist.m3u8"),
            container: ContainerHint::Mp3,
        },
        codec: AudioCodec::Mp3,
        bitrate_kbps: Some(128),
        expires_at: None,
        loudness: None,
    };

    let rt = tokio::runtime::Handle::current();
    let net_for_open = net.clone();
    let stream = tokio::task::spawn_blocking(move || {
        dore_audio::HlsAudioStream::open(
            net_for_open,
            rt,
            store,
            track_uri,
            resolved,
            Arc::new(dore_audio::NoopReResolver),
        )
    })
    .await
    .unwrap()
    .unwrap();

    assert_eq!(manifest_hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        net.circuit_state(dore_domain::ProviderKind::SoundCloud),
        dore_net::CircuitStateSnapshot::Closed {
            consecutive_failures: 0
        }
    );
    drop(stream);
}
