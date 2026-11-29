#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! End-to-end tests executing the compiled `dore-cli` binary against a local HTTP server
//! to verify every required command: `login`, `whoami`, `search`, `resolve`, `download`
//! (both AES-128-CTR `encraw` decryption and HLS `#EXT-X-MAP` assembly), `likes`, `playlists`,
//! and multi-batch `wave` with feedback delivery.

use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use dore_provider_yandex::{ENCRAW_DEFAULT_IV, decrypt_aes128_ctr_at_offset};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const FIXTURE_YM_ACCOUNT: &str = include_str!("../../../fixtures/yandex/account_status.json");
const FIXTURE_YM_SEARCH: &str = include_str!("../../../fixtures/yandex/search_tracks.json");
const FIXTURE_YM_TRACKS: &str = include_str!("../../../fixtures/yandex/tracks_batch.json");
const FIXTURE_YM_LIKES: &str = include_str!("../../../fixtures/yandex/likes_tracks.json");
const FIXTURE_YM_PLAYLISTS: &str = include_str!("../../../fixtures/yandex/playlists_list.json");
const FIXTURE_YM_PLAYLIST_FULL: &str = include_str!("../../../fixtures/yandex/playlist_full.json");
const FIXTURE_YM_WAVE_NEW: &str = include_str!("../../../fixtures/yandex/rotor_session_new.json");
const FIXTURE_YM_WAVE_BATCH: &str =
    include_str!("../../../fixtures/yandex/rotor_tracks_batch.json");

const FIXTURE_SC_LANDING: &str = include_str!("../../../fixtures/soundcloud/landing.html");
const FIXTURE_SC_BUNDLE: &str = include_str!("../../../fixtures/soundcloud/app_bundle.js");
const FIXTURE_SC_SEARCH: &str = include_str!("../../../fixtures/soundcloud/search_tracks.json");
const FIXTURE_SC_HLS: &str = include_str!("../../../fixtures/soundcloud/hls_fmp4_aac.m3u8");

const ENCRAW_KEY_HEX: &str = "00112233445566778899aabbccddeeff";
const ENCRAW_KEY: [u8; 16] = [
    0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
];

async fn read_req_line_and_host(socket: &mut TcpStream) -> (String, String) {
    let mut buf = [0u8; 4096];
    let mut data = Vec::new();
    let mut expected: Option<usize> = None;
    loop {
        match socket.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if expected.is_none()
                    && let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    let hdrs = String::from_utf8_lossy(&data[..end]);
                    let len = hdrs
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.eq_ignore_ascii_case("content-length") {
                                v.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    expected = Some(end + len);
                }
                if let Some(total) = expected
                    && data.len() >= total
                {
                    break;
                }
            }
        }
    }
    let raw = String::from_utf8_lossy(&data);
    let line = raw.lines().next().unwrap_or_default().to_owned();
    let host = raw
        .lines()
        .find_map(|l| {
            l.strip_prefix("Host: ")
                .or_else(|| l.strip_prefix("host: "))
        })
        .unwrap_or("127.0.0.1")
        .trim()
        .to_owned();
    (line, host)
}

async fn write_bytes_resp(socket: &mut TcpStream, status: &str, ctype: &str, body: &[u8]) {
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all(hdr.as_bytes()).await;
    let _ = socket.write_all(body).await;
    let _ = socket.shutdown().await;
}

async fn run_cli(args: &[&str]) -> String {
    let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let bin = env!("CARGO_BIN_EXE_dore-cli");

    let out = tokio::task::spawn_blocking(move || {
        Command::new(bin)
            .args(&owned_args)
            .env("DORE_YANDEX_TOKEN", "y0_cli_e2e_test_token")
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "dore-cli {args:?} failed (code {:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    stdout
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_cli_commands_succeed_end_to_end_including_encraw_and_hls_downloads() {
    let plain_flac_payload: Vec<u8> =
        b"fLaC\x00\x00\x00\x22TEST_DECRYPTED_LOSSLESS_AUDIO_PAYLOAD_1234567890".repeat(32);
    let mut encrypted_flac = plain_flac_payload.clone();
    decrypt_aes128_ctr_at_offset(&ENCRAW_KEY, &ENCRAW_DEFAULT_IV, 0, &mut encrypted_flac);
    let encrypted_flac = Arc::new(encrypted_flac);

    let feedback_hits = Arc::new(AtomicUsize::new(0));
    let fb_ref = Arc::clone(&feedback_hits);
    let enc_ref = Arc::clone(&encrypted_flac);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let fb = Arc::clone(&fb_ref);
            let enc = Arc::clone(&enc_ref);
            tokio::spawn(async move {
                let (line, host) = read_req_line_and_host(&mut socket).await;
                let origin = format!("http://{host}");

                if line.starts_with("GET /account/status") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/json",
                        FIXTURE_YM_ACCOUNT.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("GET /search?") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/json",
                        FIXTURE_YM_SEARCH.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("POST /tracks ") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/json",
                        FIXTURE_YM_TRACKS.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("GET /get-file-info?") {
                    let body = format!(
                        r#"{{"result":{{"downloadInfo":{{"codec":"flac","bitrate":1024,"transport":"encraw","key":"{ENCRAW_KEY_HEX}","url":"{origin}/cdn/ym/43127890.encraw"}}}}}}"#
                    );
                    write_bytes_resp(&mut socket, "200 OK", "application/json", body.as_bytes())
                        .await;
                } else if line.starts_with("GET /cdn/ym/43127890.encraw") {
                    write_bytes_resp(&mut socket, "200 OK", "application/octet-stream", &enc).await;
                } else if line.starts_with("GET /users/1092837465/likes/tracks") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/json",
                        FIXTURE_YM_LIKES.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("GET /users/1092837465/playlists/list") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/json",
                        FIXTURE_YM_PLAYLISTS.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("GET /users/1092837465/playlists/1003") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/json",
                        FIXTURE_YM_PLAYLIST_FULL.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("POST /rotor/session/new") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/json",
                        FIXTURE_YM_WAVE_NEW.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("POST /rotor/session/sess-ym-wave-001/tracks") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/json",
                        FIXTURE_YM_WAVE_BATCH.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("POST /rotor/session/sess-ym-wave-001/feedback") {
                    fb.fetch_add(1, Ordering::SeqCst);
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/json",
                        br#"{"result":"ok"}"#,
                    )
                    .await;
                } else if line.starts_with("GET / ") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "text/html",
                        FIXTURE_SC_LANDING.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("GET /assets/48-app-config.js") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/javascript",
                        FIXTURE_SC_BUNDLE.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("GET /search/tracks?") {
                    let body = FIXTURE_SC_SEARCH.replace("https://api-v2.soundcloud.test", &origin);
                    write_bytes_resp(&mut socket, "200 OK", "application/json", body.as_bytes())
                        .await;
                } else if line.starts_with("GET /tracks/901234567?") {
                    let rewritten =
                        FIXTURE_SC_SEARCH.replace("https://api-v2.soundcloud.test", &origin);
                    let parsed: serde_json::Value = serde_json::from_str(&rewritten).unwrap();
                    let t0 = serde_json::to_string(&parsed["collection"][0]).unwrap();
                    write_bytes_resp(&mut socket, "200 OK", "application/json", t0.as_bytes())
                        .await;
                } else if line.starts_with("GET /media/901234567/hls_aac?") {
                    let body = format!(r#"{{"url":"{origin}/cdn/sc/track901.m3u8"}}"#);
                    write_bytes_resp(&mut socket, "200 OK", "application/json", body.as_bytes())
                        .await;
                } else if line.starts_with("GET /cdn/sc/track901.m3u8") {
                    write_bytes_resp(
                        &mut socket,
                        "200 OK",
                        "application/vnd.apple.mpegurl",
                        FIXTURE_SC_HLS.as_bytes(),
                    )
                    .await;
                } else if line.starts_with("GET /cdn/sc/init-aac-160k.mp4") {
                    write_bytes_resp(&mut socket, "200 OK", "audio/mp4", b"[INIT_MP4]").await;
                } else if line.starts_with("GET /cdn/sc/seg-000.m4s") {
                    write_bytes_resp(&mut socket, "200 OK", "audio/mp4", b"[SEG0]").await;
                } else if line.starts_with("GET /cdn/sc/seg-001.m4s") {
                    write_bytes_resp(&mut socket, "200 OK", "audio/mp4", b"[SEG1]").await;
                } else if line.starts_with("GET /cdn/sc/seg-002.m4s") {
                    write_bytes_resp(&mut socket, "200 OK", "audio/mp4", b"[SEG2]").await;
                } else {
                    write_bytes_resp(&mut socket, "404 Not Found", "application/json", b"{}").await;
                }
            });
        }
    });

    let base_flags = [
        "--yandex-base-url",
        base_url.as_str(),
        "--sc-api-base-url",
        base_url.as_str(),
        "--sc-web-base-url",
        base_url.as_str(),
    ];

    // 1. login (--no-save) & whoami
    let mut args = base_flags.to_vec();
    args.extend(["login", "--token", "y0_cli_e2e_test_token", "--no-save"]);
    let login_out = run_cli(&args).await;
    assert!(login_out.contains("dore_listener"));
    assert!(login_out.contains("1092837465"));

    let mut args = base_flags.to_vec();
    args.push("whoami");
    let whoami_out = run_cli(&args).await;
    assert!(whoami_out.contains("dore_listener"));

    // 2. search (both providers)
    let mut args = base_flags.to_vec();
    args.extend(["search", "bones", "--limit", "10"]);
    let search_out = run_cli(&args).await;
    assert!(search_out.contains("dore://yandex/43127890"));
    assert!(search_out.contains("dore://soundcloud/901234567"));

    // 3. resolve (Yandex FLAC encraw & SoundCloud HLS #EXT-X-MAP)
    let mut args = base_flags.to_vec();
    args.extend(["resolve", "dore://yandex/43127890", "--quality", "lossless"]);
    let ym_resolve_out = run_cli(&args).await;
    assert!(ym_resolve_out.contains("Flac"));
    assert!(ym_resolve_out.contains("AES-128-CTR"));

    let mut args = base_flags.to_vec();
    args.extend(["resolve", "dore://soundcloud/901234567"]);
    let sc_resolve_out = run_cli(&args).await;
    assert!(sc_resolve_out.contains("AacLc"));
    assert!(sc_resolve_out.contains("#EXT-X-MAP:"));

    // 4. download Yandex encraw -> decrypted bit-for-bit match!
    let tmp_dir = std::env::temp_dir().join(format!("dore_cli_e2e_{}", std::process::id()));
    let flac_out_path = tmp_dir.join("track_ym.flac");
    let flac_out_str = flac_out_path.to_string_lossy().into_owned();
    let mut args = base_flags.to_vec();
    args.extend([
        "download",
        "dore://yandex/43127890",
        "--output",
        &flac_out_str,
    ]);
    let dl_ym_out = run_cli(&args).await;
    assert!(dl_ym_out.contains("AES-128-CTR"));
    let written_flac = std::fs::read(&flac_out_path).unwrap();
    assert_eq!(written_flac, plain_flac_payload);

    // 5. download SoundCloud HLS -> init map + 3 segments assembled cleanly!
    let m4a_out_path = tmp_dir.join("track_sc.m4a");
    let m4a_out_str = m4a_out_path.to_string_lossy().into_owned();
    let mut args = base_flags.to_vec();
    args.extend([
        "download",
        "dore://soundcloud/901234567",
        "--output",
        &m4a_out_str,
    ]);
    let dl_sc_out = run_cli(&args).await;
    assert!(dl_sc_out.contains("3 сегментов"));
    let written_m4a = std::fs::read(&m4a_out_path).unwrap();
    assert_eq!(&written_m4a[..], b"[INIT_MP4][SEG0][SEG1][SEG2]");

    // 6. likes & playlists
    let mut args = base_flags.to_vec();
    args.extend(["likes", "--limit", "5"]);
    let likes_out = run_cli(&args).await;
    assert!(likes_out.contains("Ревизия лайков: 77"));

    let mut args = base_flags.to_vec();
    args.extend(["playlists", "--kind", "1003"]);
    let pl_out = run_cli(&args).await;
    assert!(pl_out.contains("Ночной драйв"));
    assert!(pl_out.contains("Solar Wind"));

    // 7. wave (3 batches + feedback events)
    let mut args = base_flags.to_vec();
    args.extend(["wave", "--batches", "3"]);
    let wave_out = run_cli(&args).await;
    assert!(wave_out.contains("Батч 1/3"));
    assert!(wave_out.contains("Батч 2/3"));
    assert!(wave_out.contains("Батч 3/3"));
    // RadioStarted (1) + 3 batches * (TrackStarted + TrackFinished) = 7 feedback calls!
    assert_eq!(feedback_hits.load(Ordering::SeqCst), 7);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
