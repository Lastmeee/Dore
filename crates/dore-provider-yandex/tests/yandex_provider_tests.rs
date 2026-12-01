#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Fixture & local HTTP server integration tests for `dore-provider-yandex`:
//! - Auth (`set_token`, `validate_token`, `logout`, Plus flag)
//! - Search + `r128` loudness + artwork normalization + geo-restricted availability
//! - Batch `POST /tracks` chunking
//! - Stream resolution: HMAC `/get-file-info` FLAC `encraw` + automatic fallback to `/download-info` MP3/AAC
//! - Likes revision sync + batch add/remove
//! - Playlists list, full hydration of bare track slots, `change-relative`, and `wrong-revision` conflict mapping
//! - Rotor "Моя волна": primary session protocol + automatic fallback to station protocol

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use chrono::Utc;
use dore_domain::{
    AudioCodec, AuthProvider, ContainerHint, LikedSyncSnapshot, MusicProvider, PlaylistDiff,
    PlaylistTrackRef, ProviderError, QualityPreference, RadioWaveProvider, SecretToken,
    StreamEncryption, StreamSource, TrackAvailability, UnavailableReason, UserLibraryProvider,
    WaveFeedbackEvent, WaveFeedbackKind, WaveSeed, WaveSettings,
};
use dore_net::{NetClient, NetClientConfig, RetryConfig};
use dore_provider_yandex::{YandexMusicProvider, YandexProviderConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const FIXTURE_ACCOUNT_STATUS: &str = include_str!("../../../fixtures/yandex/account_status.json");
const FIXTURE_SEARCH_TRACKS: &str = include_str!("../../../fixtures/yandex/search_tracks.json");
const FIXTURE_TRACKS_BATCH: &str = include_str!("../../../fixtures/yandex/tracks_batch.json");
const FIXTURE_FILE_INFO_FLAC: &str =
    include_str!("../../../fixtures/yandex/get_file_info_flac_encraw.json");
const FIXTURE_DOWNLOAD_SPEC_XML: &str =
    include_str!("../../../fixtures/yandex/download_info_spec.xml");
const FIXTURE_LIKES_TRACKS: &str = include_str!("../../../fixtures/yandex/likes_tracks.json");
const FIXTURE_PLAYLISTS_LIST: &str = include_str!("../../../fixtures/yandex/playlists_list.json");
const FIXTURE_PLAYLIST_FULL: &str = include_str!("../../../fixtures/yandex/playlist_full.json");
const FIXTURE_WRONG_REVISION: &str =
    include_str!("../../../fixtures/yandex/wrong_revision_error.json");
const FIXTURE_ROTOR_SESSION_NEW: &str =
    include_str!("../../../fixtures/yandex/rotor_session_new.json");
const FIXTURE_ROTOR_TRACKS_BATCH: &str =
    include_str!("../../../fixtures/yandex/rotor_tracks_batch.json");

struct CapturedRequest {
    request_line: String,
    raw: String,
}

async fn read_http_request(socket: &mut TcpStream) -> CapturedRequest {
    let mut buf = [0u8; 4096];
    let mut data = Vec::new();
    let mut expected_total: Option<usize> = None;

    loop {
        match socket.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if expected_total.is_none()
                    && let Some(hdr_end) = data.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let headers_end = hdr_end + 4;
                    let hdr_str = String::from_utf8_lossy(&data[..headers_end]);
                    let content_len = hdr_str
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            if k.eq_ignore_ascii_case("content-length") {
                                v.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    expected_total = Some(headers_end + content_len);
                }

                if let Some(total) = expected_total
                    && data.len() >= total
                {
                    break;
                }
            }
        }
    }

    let raw = String::from_utf8_lossy(&data).into_owned();
    let request_line = raw.lines().next().unwrap_or_default().to_owned();
    CapturedRequest { request_line, raw }
}

async fn write_json(socket: &mut TcpStream, status_line: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes()).await;
    let _ = socket.shutdown().await;
}

async fn spawn_ym_mock<F, Fut>(handler: F) -> String
where
    F: Fn(CapturedRequest, TcpStream) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let req = read_http_request(&mut socket).await;
                h(req, socket).await;
            });
        }
    });

    format!("http://{addr}")
}

fn build_provider(base_url: String) -> YandexMusicProvider {
    let net_cfg = NetClientConfig {
        retry: RetryConfig {
            max_retries: 1,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(30),
            max_retry_after: Duration::from_secs(1),
            jitter_ratio: 0.0,
        },
        ..Default::default()
    };
    let net = NetClient::new(net_cfg).unwrap();
    let cfg = YandexProviderConfig {
        base_url,
        tracks_batch_size: 2,
        ..Default::default()
    };
    YandexMusicProvider::new(net, cfg)
}

#[tokio::test]
async fn auth_search_r128_and_batched_tracks_work_against_fixtures() {
    let post_tracks_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&post_tracks_calls);

    let base_url = spawn_ym_mock(move |req, mut socket| {
        let calls = Arc::clone(&calls_ref);
        async move {
            assert!(
                req.raw
                    .to_ascii_lowercase()
                    .contains("x-yandex-music-client:")
            );

            if req.request_line.starts_with("GET /account/status") {
                assert!(req.raw.contains("OAuth y0_test_token"));
                write_json(&mut socket, "200 OK", FIXTURE_ACCOUNT_STATUS).await;
            } else if req.request_line.starts_with("GET /search?") {
                write_json(&mut socket, "200 OK", FIXTURE_SEARCH_TRACKS).await;
            } else if req.request_line.starts_with("POST /tracks ") {
                calls.fetch_add(1, Ordering::SeqCst);
                write_json(&mut socket, "200 OK", FIXTURE_TRACKS_BATCH).await;
            } else {
                write_json(&mut socket, "404 Not Found", "{}").await;
            }
        }
    })
    .await;

    let provider = build_provider(base_url);
    let account = provider
        .set_token(SecretToken::new("y0_test_token").unwrap())
        .await
        .unwrap();

    assert_eq!(account.uid, "1092837465");
    assert_eq!(account.login, "dore_listener");
    assert!(account.has_plus);

    let results = provider.search_tracks("arctic", 10).await.unwrap();
    assert_eq!(results.len(), 2);

    let first = &results[0];
    assert_eq!(first.uri.to_string(), "dore://yandex/43127890");
    assert_eq!(first.title, "Midnight Sun (Club Edit)");
    assert_eq!(first.artists_display(), "Aurora Borealis");
    assert_eq!(first.isrc.as_deref(), Some("RU-A01-26-00001"));
    assert!(first.explicit);
    assert_eq!(
        first.artwork_url.as_deref(),
        Some("https://avatars.yandex.net/get-music-content/12345/abcdef01/400x400")
    );
    let loudness = first.loudness.expect("r128 loudness should be parsed");
    assert!((loudness.integrated_lufs - (-10.42)).abs() < 1e-3);
    assert!((loudness.true_peak_db.unwrap() - (-0.15)).abs() < 1e-3);

    // Second track in fixture is geo-restricted
    assert_eq!(
        results[1].availability,
        TrackAvailability::Unavailable(UnavailableReason::Region)
    );

    // `tracks_batch_size` is set to 2 in test config -> 3 IDs must issue 2 `POST /tracks` calls
    let batch_tracks = provider
        .get_tracks(&[
            "55443322".to_owned(),
            "43127890".to_owned(),
            "11111111".to_owned(),
        ])
        .await
        .unwrap();
    assert_eq!(post_tracks_calls.load(Ordering::SeqCst), 2);
    assert!(!batch_tracks.is_empty());

    provider.logout().await.unwrap();
    assert_eq!(
        provider.validate_token().await.unwrap_err(),
        ProviderError::Unauthorized
    );
}

#[tokio::test]
async fn resolves_lossless_flac_encraw_and_falls_back_to_classic_download_info() {
    let base_url = spawn_ym_mock(|req, mut socket| async move {
        if req.request_line.starts_with("GET /get-file-info?") {
            assert!(req.request_line.contains("sign="));
            if req.request_line.contains("trackId=43127890") {
                write_json(&mut socket, "200 OK", FIXTURE_FILE_INFO_FLAC).await;
            } else {
                // Force fallback to classic `/tracks/{id}/download-info`
                write_json(&mut socket, "404 Not Found", "{}").await;
            }
        } else if req
            .request_line
            .starts_with("GET /tracks/777000/download-info")
        {
            // Host points back to this same mock server's dynamic address read from Host header
            let host_hdr = req
                .raw
                .lines()
                .find_map(|l| l.strip_prefix("Host: ").or_else(|| l.strip_prefix("host: ")))
                .unwrap_or("127.0.0.1")
                .trim();
            let list_json = format!(
                r#"{{
                  "result": [
                    {{
                      "codec": "mp3",
                      "bitrateInKbps": 320,
                      "gain": false,
                      "preview": false,
                      "downloadInfoUrl": "http://{host_hdr}/storage-desc/777000",
                      "direct": false
                    }}
                  ]
                }}"#
            );
            write_json(&mut socket, "200 OK", &list_json).await;
        } else if req.request_line.starts_with("GET /storage-desc/777000") {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                FIXTURE_DOWNLOAD_SPEC_XML.len(),
                FIXTURE_DOWNLOAD_SPEC_XML
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        } else {
            write_json(&mut socket, "404 Not Found", "{}").await;
        }
    })
    .await;

    let provider = build_provider(base_url);

    // 1. Primary path: `/get-file-info` lossless FLAC + AES-128-CTR (`encraw`)
    let flac_stream = provider
        .resolve_stream("43127890:77001", QualityPreference::Lossless)
        .await
        .unwrap();
    assert_eq!(flac_stream.codec, AudioCodec::Flac);
    assert_eq!(flac_stream.bitrate_kbps, Some(1045));
    match flac_stream.source {
        StreamSource::Progressive {
            url,
            encryption: Some(StreamEncryption::Aes128Ctr { key, iv }),
            container,
            ..
        } => {
            assert!(url.ends_with("/43127890.flac"));
            assert_eq!(container, ContainerHint::Flac);
            assert_eq!(iv, [0u8; 16]);
            assert_eq!(key[0], 0x00);
            assert_eq!(key[15], 0xff);
        }
        other => panic!("expected encrypted progressive FLAC stream, got {other:?}"),
    }

    // 2. Fallback path: `/get-file-info` unavailable -> `/tracks/777000/download-info` -> XML -> signed MP3 320
    let fallback_stream = provider
        .resolve_stream("777000", QualityPreference::Lossless)
        .await
        .unwrap();
    assert_eq!(fallback_stream.codec, AudioCodec::Mp3);
    assert_eq!(fallback_stream.bitrate_kbps, Some(320));
    match fallback_stream.source {
        StreamSource::Progressive {
            url,
            encryption: None,
            container,
            ..
        } => {
            assert_eq!(container, ContainerHint::Mp3);
            assert!(url.starts_with("https://s42sas.storage.yandex.net/get-mp3/"));
            assert!(url.ends_with("/track-43127890.mp3"));
        }
        other => panic!("expected unencrypted MP3 fallback stream, got {other:?}"),
    }
}

#[tokio::test]
async fn likes_playlists_hydration_and_wrong_revision_conflict_work() {
    let base_url = spawn_ym_mock(|req, mut socket| async move {
        if req.request_line.starts_with("GET /account/status") {
            write_json(&mut socket, "200 OK", FIXTURE_ACCOUNT_STATUS).await;
        } else if req
            .request_line
            .starts_with("GET /users/1092837465/likes/tracks")
        {
            write_json(&mut socket, "200 OK", FIXTURE_LIKES_TRACKS).await;
        } else if req
            .request_line
            .starts_with("POST /users/1092837465/likes/tracks/add-multiple")
        {
            write_json(&mut socket, "200 OK", r#"{"result":{"revision":78}}"#).await;
        } else if req
            .request_line
            .starts_with("GET /users/1092837465/playlists/list")
        {
            write_json(&mut socket, "200 OK", FIXTURE_PLAYLISTS_LIST).await;
        } else if req
            .request_line
            .starts_with("GET /users/1092837465/playlists/1003")
        {
            write_json(&mut socket, "200 OK", FIXTURE_PLAYLIST_FULL).await;
        } else if req.request_line.starts_with("POST /tracks ") {
            write_json(&mut socket, "200 OK", FIXTURE_TRACKS_BATCH).await;
        } else if req
            .request_line
            .starts_with("POST /users/1092837465/playlists/1003/change-relative")
        {
            if req.raw.contains("revision=42") {
                write_json(
                    &mut socket,
                    "200 OK",
                    r#"{"result":{"uid":1092837465,"kind":1003,"title":"Ночной драйв","revision":43}}"#,
                )
                .await;
            } else {
                write_json(&mut socket, "400 Bad Request", FIXTURE_WRONG_REVISION).await;
            }
        } else {
            write_json(&mut socket, "404 Not Found", "{}").await;
        }
    })
    .await;

    let provider = YandexMusicProvider::with_token(
        NetClient::new(NetClientConfig::default()).unwrap(),
        YandexProviderConfig {
            base_url,
            ..Default::default()
        },
        SecretToken::new("y0_valid_token").unwrap(),
    );

    // Revision match -> Unchanged
    assert_eq!(
        provider.fetch_liked_tracks(Some(77)).await.unwrap(),
        LikedSyncSnapshot::Unchanged { revision: 77 }
    );

    // Revision outdated -> Updated with 2 entries
    match provider.fetch_liked_tracks(Some(70)).await.unwrap() {
        LikedSyncSnapshot::Updated { revision, entries } => {
            assert_eq!(revision, 77);
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].native_id, "43127890");
            assert_eq!(entries[1].native_id, "55443322");
        }
        other => panic!("expected Updated snapshot, got {other:?}"),
    }

    let new_likes_rev = provider
        .set_tracks_liked(&["999111".to_owned()], true)
        .await
        .unwrap();
    assert_eq!(new_likes_rev, 78);

    // Playlists list + full playlist (slot 0 embedded, slot 1 hydrated via POST /tracks!)
    let summaries = provider.fetch_user_playlists().await.unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].playlist_kind, "1003");
    assert_eq!(summaries[0].revision, 42);

    let full = provider.fetch_playlist("1003").await.unwrap();
    assert_eq!(full.tracks.len(), 2);
    assert_eq!(full.tracks[0].title, "Midnight Sun");
    assert_eq!(full.tracks[1].title, "Solar Wind");

    // Successful change-relative returns new server revision 43
    let diff = PlaylistDiff::insert(
        0,
        vec![PlaylistTrackRef {
            native_id: "43127890".to_owned(),
            album_id: Some("77001".to_owned()),
        }],
    );
    let rev_after = provider
        .change_playlist("1003", 42, diff.clone())
        .await
        .unwrap();
    assert_eq!(rev_after, 43);

    // Stale revision 41 -> `ProviderError::RevisionConflict`
    let conflict_err = provider
        .change_playlist("1003", 41, diff)
        .await
        .unwrap_err();
    assert!(matches!(
        conflict_err,
        ProviderError::RevisionConflict { .. }
    ));
}

#[tokio::test]
async fn rotor_wave_supports_session_protocol_and_station_fallback() {
    // 1. Primary session protocol
    let feedback_hits = Arc::new(AtomicUsize::new(0));
    let fb_ref = Arc::clone(&feedback_hits);

    let session_url = spawn_ym_mock(move |req, mut socket| {
        let fb = Arc::clone(&fb_ref);
        async move {
            if req.request_line.starts_with("POST /rotor/session/new") {
                assert!(req.raw.contains("user:onyourwave"));
                write_json(&mut socket, "200 OK", FIXTURE_ROTOR_SESSION_NEW).await;
            } else if req
                .request_line
                .starts_with("POST /rotor/session/sess-ym-wave-001/tracks")
            {
                write_json(&mut socket, "200 OK", FIXTURE_ROTOR_TRACKS_BATCH).await;
            } else if req
                .request_line
                .starts_with("POST /rotor/session/sess-ym-wave-001/feedback")
            {
                assert!(req.raw.contains("totalPlayedSeconds"));
                fb.fetch_add(1, Ordering::SeqCst);
                write_json(&mut socket, "200 OK", r#"{"result":"ok"}"#).await;
            } else {
                write_json(&mut socket, "404 Not Found", "{}").await;
            }
        }
    })
    .await;

    let provider = YandexMusicProvider::with_token(
        NetClient::new(NetClientConfig::default()).unwrap(),
        YandexProviderConfig {
            base_url: session_url,
            ..Default::default()
        },
        SecretToken::new("y0_wave_token").unwrap(),
    );

    let session = provider
        .start_wave(
            &[WaveSeed::OnYourWave],
            &WaveSettings {
                diversity: Some("discover".to_owned()),
                mood_energy: Some("active".to_owned()),
                language: None,
            },
        )
        .await
        .unwrap();

    assert_eq!(session.session_id, "sess-ym-wave-001");
    assert_eq!(session.initial_batch.batch_id, "batch-wave-001");
    assert_eq!(session.initial_batch.tracks.len(), 1);
    assert!(session.initial_batch.tracks[0].liked);

    let next = provider
        .next_batch(&session, &["43127890".to_owned()])
        .await
        .unwrap();
    assert_eq!(next.batch_id, "batch-wave-002");
    assert_eq!(next.tracks[0].track.title, "Solar Wind");

    provider
        .send_feedback(
            &session,
            WaveFeedbackEvent {
                timestamp: Utc::now(),
                from: "dore-desktop".to_owned(),
                kind: WaveFeedbackKind::Skip {
                    track_id: "43127890".to_owned(),
                    batch_id: "batch-wave-001".to_owned(),
                    total_played: Duration::from_secs(14),
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(feedback_hits.load(Ordering::SeqCst), 1);

    // 2. Fallback station protocol when `/rotor/session/new` returns 404
    let station_fb_hits = Arc::new(AtomicUsize::new(0));
    let sfb_ref = Arc::clone(&station_fb_hits);

    let fallback_url = spawn_ym_mock(move |req, mut socket| {
        let sfb = Arc::clone(&sfb_ref);
        async move {
            if req.request_line.starts_with("POST /rotor/session/new") {
                write_json(&mut socket, "404 Not Found", "{}").await;
            } else if req
                .request_line
                .starts_with("GET /rotor/station/user:onyourwave/tracks")
            {
                write_json(&mut socket, "200 OK", FIXTURE_ROTOR_TRACKS_BATCH).await;
            } else if req
                .request_line
                .starts_with("POST /rotor/station/user:onyourwave/feedback")
            {
                sfb.fetch_add(1, Ordering::SeqCst);
                write_json(&mut socket, "200 OK", r#"{"result":"ok"}"#).await;
            } else {
                write_json(&mut socket, "404 Not Found", "{}").await;
            }
        }
    })
    .await;

    let fallback_provider = YandexMusicProvider::with_token(
        NetClient::new(NetClientConfig::default()).unwrap(),
        YandexProviderConfig {
            base_url: fallback_url,
            ..Default::default()
        },
        SecretToken::new("y0_wave_token").unwrap(),
    );

    let fallback_session = fallback_provider
        .start_wave(&[WaveSeed::OnYourWave], &WaveSettings::default())
        .await
        .unwrap();
    assert_eq!(fallback_session.session_id, "station:user:onyourwave");
    assert_eq!(fallback_session.initial_batch.tracks.len(), 1);

    fallback_provider
        .send_feedback(
            &fallback_session,
            WaveFeedbackEvent {
                timestamp: Utc::now(),
                from: "dore-desktop".to_owned(),
                kind: WaveFeedbackKind::RadioStarted,
            },
        )
        .await
        .unwrap();
    assert_eq!(station_fb_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn search_tolerates_duplicate_albums_field_and_null_arrays() {
    let base_url = spawn_ym_mock(|req, mut socket| async move {
        if req.request_line.starts_with("GET /search?") {
            assert!(req.request_line.contains("nocorrect=false"));
            let body = r#"{
              "result": {
                "tracks": {
                  "results": [
                    {
                      "id": 1001,
                      "title": "Duplicate Albums Track",
                      "durationMs": 180000,
                      "available": true,
                      "artists": [{"id": 10, "name": "Artist One"}],
                      "albums": [{"id": 20, "title": "Old Album"}],
                      "albums": [{"id": 21, "title": "Final Album", "year": 2026}]
                    },
                    {
                      "id": "1002",
                      "title": "Null Arrays Track",
                      "durationMs": 200000,
                      "available": true,
                      "disclaimers": null,
                      "artists": null,
                      "albums": null
                    }
                  ]
                }
              }
            }"#;
            write_json(&mut socket, "200 OK", body).await;
        } else {
            write_json(&mut socket, "404 Not Found", "{}").await;
        }
    })
    .await;

    let provider = build_provider(base_url);
    let results = provider.search_tracks("test", 10).await.unwrap();
    assert_eq!(results.len(), 2);

    assert_eq!(results[0].title, "Duplicate Albums Track");
    let album = results[0].album.as_ref().expect("album should be parsed");
    assert_eq!(album.title, "Final Album");
    assert_eq!(album.year, Some(2026));

    assert_eq!(results[1].title, "Null Arrays Track");
    assert!(results[1].artists.is_empty());
    assert!(results[1].album.is_none());
}
