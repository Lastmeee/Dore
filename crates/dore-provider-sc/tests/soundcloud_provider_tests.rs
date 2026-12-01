#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Integration & fixture tests for `dore-provider-sc`:
//! - Cold `client_id` extraction from HTML + JS bundle
//! - Automatic `client_id` rotation on `401`/`403` + 10-minute cooldown enforcement
//! - Search + metadata cleaning (`Artist - Title (prod. ...) [Free DL]`) + `-t500x500` artwork
//! - Detection of DRM (`ctr-encrypted-hls`) and 30s preview (`SNIP` / `snipped`) -> `UnavailableReason`
//! - Stream resolution selecting HLS AAC fMP4 (`#EXT-X-MAP` + `.m4s` seek segments)

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use dore_domain::{
    AudioCodec, ContainerHint, MusicProvider, ProviderError, QualityPreference, StreamSource,
    TrackAvailability, UnavailableReason,
};
use dore_net::{NetClient, NetClientConfig, RetryConfig};
use dore_provider_sc::{SoundCloudProvider, SoundCloudProviderConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const FIXTURE_LANDING_HTML: &str = include_str!("../../../fixtures/soundcloud/landing.html");
const FIXTURE_APP_BUNDLE_JS: &str = include_str!("../../../fixtures/soundcloud/app_bundle.js");
const FIXTURE_SEARCH_JSON: &str = include_str!("../../../fixtures/soundcloud/search_tracks.json");
const FIXTURE_HLS_M3U8: &str = include_str!("../../../fixtures/soundcloud/hls_fmp4_aac.m3u8");

const VALID_CLIENT_ID: &str = "ScLiveTestClientId0123456789AbCd";

async fn read_request_line_and_host(socket: &mut TcpStream) -> (String, String) {
    let mut buf = [0u8; 4096];
    let mut collected = Vec::new();
    loop {
        match socket.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                collected.extend_from_slice(&buf[..n]);
                if collected.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    let raw = String::from_utf8_lossy(&collected);
    let req_line = raw.lines().next().unwrap_or_default().to_owned();
    let host = raw
        .lines()
        .find_map(|l| {
            l.strip_prefix("Host: ")
                .or_else(|| l.strip_prefix("host: "))
        })
        .unwrap_or("127.0.0.1")
        .trim()
        .to_owned();
    (req_line, host)
}

async fn write_resp(socket: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let raw = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(raw.as_bytes()).await;
    let _ = socket.shutdown().await;
}

async fn spawn_sc_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_origin = format!("http://{addr}");
    let scrape_hits = Arc::new(AtomicUsize::new(0));
    let scrape_ref = Arc::clone(&scrape_hits);

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let scrapes = Arc::clone(&scrape_ref);
            tokio::spawn(async move {
                let (req_line, host) = read_request_line_and_host(&mut socket).await;
                let dynamic_origin = format!("http://{host}");

                if req_line.starts_with("GET / ") {
                    scrapes.fetch_add(1, Ordering::SeqCst);
                    write_resp(&mut socket, "200 OK", "text/html", FIXTURE_LANDING_HTML).await;
                } else if req_line.starts_with("GET /assets/0-runtime.js") {
                    write_resp(
                        &mut socket,
                        "200 OK",
                        "application/javascript",
                        "var x = 1;",
                    )
                    .await;
                } else if req_line.starts_with("GET /assets/48-app-config.js") {
                    write_resp(
                        &mut socket,
                        "200 OK",
                        "application/javascript",
                        FIXTURE_APP_BUNDLE_JS,
                    )
                    .await;
                } else if req_line.starts_with("GET /search/tracks?") {
                    if !req_line.contains(&format!("client_id={VALID_CLIENT_ID}")) {
                        write_resp(&mut socket, "401 Unauthorized", "application/json", "{}").await;
                        return;
                    }
                    let rewritten = FIXTURE_SEARCH_JSON
                        .replace("https://api-v2.soundcloud.test", &dynamic_origin);
                    write_resp(&mut socket, "200 OK", "application/json", &rewritten).await;
                } else if req_line.starts_with("GET /tracks/901234567?") {
                    if !req_line.contains(&format!("client_id={VALID_CLIENT_ID}")) {
                        write_resp(&mut socket, "403 Forbidden", "application/json", "{}").await;
                        return;
                    }
                    let rewritten = FIXTURE_SEARCH_JSON
                        .replace("https://api-v2.soundcloud.test", &dynamic_origin);
                    let parsed: serde_json::Value = serde_json::from_str(&rewritten).unwrap();
                    let track_json = serde_json::to_string(&parsed["collection"][0]).unwrap();
                    write_resp(&mut socket, "200 OK", "application/json", &track_json).await;
                } else if req_line.starts_with("GET /tracks/902222222?") {
                    let parsed: serde_json::Value =
                        serde_json::from_str(FIXTURE_SEARCH_JSON).unwrap();
                    let track_json = serde_json::to_string(&parsed["collection"][1]).unwrap();
                    write_resp(&mut socket, "200 OK", "application/json", &track_json).await;
                } else if req_line.starts_with("GET /media/901234567/hls_aac?") {
                    let body = format!(r#"{{"url":"{dynamic_origin}/cdn/hls/track901.m3u8"}}"#);
                    write_resp(&mut socket, "200 OK", "application/json", &body).await;
                } else if req_line.starts_with("GET /cdn/hls/track901.m3u8") {
                    write_resp(
                        &mut socket,
                        "200 OK",
                        "application/vnd.apple.mpegurl",
                        FIXTURE_HLS_M3U8,
                    )
                    .await;
                } else {
                    write_resp(&mut socket, "404 Not Found", "application/json", "{}").await;
                }
            });
        }
    });

    (base_origin, scrape_hits)
}

#[tokio::test]
async fn rotates_stale_client_id_cleans_metadata_and_resolves_hls_fmp4_stream() {
    let (origin, scrape_hits) = spawn_sc_server().await;

    let net = NetClient::new(NetClientConfig {
        retry: RetryConfig {
            max_retries: 1,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(30),
            max_retry_after: Duration::from_secs(1),
            jitter_ratio: 0.0,
        },
        ..Default::default()
    })
    .unwrap();

    let cfg = SoundCloudProviderConfig {
        web_base_url: origin.clone(),
        api_base_url: origin.clone(),
        min_client_id_refresh_interval: Duration::from_secs(600),
        max_script_bundles_to_scan: 4,
        tracks_batch_size: 50,
    };

    // Start with a STALE cached `client_id` -> triggers 401 -> scrapes fresh `client_id` once -> retries cleanly!
    let provider = SoundCloudProvider::with_cached_client_id(
        net,
        cfg,
        Some("StaleExpiredClientId000000000000".to_owned()),
    );

    let tracks = provider.search_tracks("bones", 10).await.unwrap();
    assert_eq!(scrape_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        provider.cached_client_id().await.as_deref(),
        Some(VALID_CLIENT_ID)
    );
    assert_eq!(tracks.len(), 3);

    // Track 0: cleaned artist/title, -t500x500 artwork, full availability
    let t0 = &tracks[0];
    assert_eq!(t0.uri.to_string(), "dore://soundcloud/901234567");
    assert_eq!(t0.title, "CtrlAltDelete");
    assert_eq!(t0.artists_display(), "BONES");
    assert_eq!(t0.isrc.as_deref(), Some("QMDA61789012"));
    assert!(t0.explicit);
    assert_eq!(t0.popularity, Some(18_500_000));
    assert_eq!(t0.availability, TrackAvailability::Available);
    assert!(t0.artwork_url.as_deref().unwrap().contains("-t500x500.jpg"));

    // Track 1: Go+ DRM-encrypted only -> DrmProtected
    assert_eq!(
        tracks[1].availability,
        TrackAvailability::Unavailable(UnavailableReason::DrmProtected)
    );

    // Track 2: 30s SNIP preview -> PreviewOnly
    assert_eq!(
        tracks[2].availability,
        TrackAvailability::Unavailable(UnavailableReason::PreviewOnly)
    );

    // Resolve stream on Track 0 -> selects Tier 1 (HLS AAC fMP4) over progressive MP3 & Opus!
    let resolved = provider
        .resolve_stream("901234567", QualityPreference::Lossless)
        .await
        .unwrap();
    assert_eq!(resolved.codec, AudioCodec::AacLc);
    assert_eq!(resolved.bitrate_kbps, Some(160));

    let manifest_url = match resolved.source {
        StreamSource::Hls {
            manifest_url,
            container,
        } => {
            assert_eq!(container, ContainerHint::Mp4);
            manifest_url
        }
        other => panic!("expected HLS fMP4 source, got {other:?}"),
    };

    // Inspect HLS manifest -> verifies `#EXT-X-MAP` init segment and `.m4s` seek offsets
    let parsed_hls = provider
        .fetch_hls_manifest(&manifest_url, ContainerHint::Mp4)
        .await
        .unwrap();
    assert_eq!(parsed_hls.detected_container, ContainerHint::Mp4);
    assert_eq!(parsed_hls.segments.len(), 3);
    assert_eq!(
        parsed_hls.primary_init_map.as_ref().unwrap().url,
        format!("{origin}/cdn/hls/init-aac-160k.mp4")
    );
    let seek_seg = parsed_hls
        .segment_for_position(Duration::from_secs(15))
        .unwrap();
    assert_eq!(seek_seg.index, 1);
    assert!(seek_seg.url.ends_with("/cdn/hls/seg-001.m4s"));
    assert!(seek_seg.init_map.is_some());

    // Resolving DRM-only track returns `ProviderError::Unavailable(DrmProtected)`
    let drm_err = provider
        .resolve_stream("902222222", QualityPreference::Lossless)
        .await
        .unwrap_err();
    assert_eq!(
        drm_err,
        ProviderError::Unavailable(UnavailableReason::DrmProtected)
    );

    // No extra HTML scrapes occurred across subsequent API calls!
    assert_eq!(scrape_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn resolve_stream_falls_back_to_next_transcoding_when_primary_returns_404() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (req_line, host) = read_request_line_and_host(&mut socket).await;
                let dynamic_origin = format!("http://{host}");

                if req_line.starts_with("GET /tracks/555111?") {
                    let body = format!(
                        r#"{{
                          "id": 555111,
                          "title": "Fallback Track",
                          "streamable": true,
                          "policy": "ALLOW",
                          "media": {{
                            "transcodings": [
                              {{
                                "url": "{dynamic_origin}/media/aac-broken",
                                "preset": "aac_160k",
                                "snipped": false,
                                "format": {{ "protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\"" }}
                              }},
                              {{
                                "url": "{dynamic_origin}/media/mp3-ok",
                                "preset": "mp3_0_0",
                                "snipped": false,
                                "format": {{ "protocol": "progressive", "mime_type": "audio/mpeg" }}
                              }}
                            ]
                          }}
                        }}"#
                    );
                    write_resp(&mut socket, "200 OK", "application/json", &body).await;
                } else if req_line.starts_with("GET /media/aac-broken?") {
                    write_resp(&mut socket, "404 Not Found", "application/json", "{}").await;
                } else if req_line.starts_with("GET /media/mp3-ok?") {
                    let body = format!(r#"{{"url":"{dynamic_origin}/cdn/track.mp3"}}"#);
                    write_resp(&mut socket, "200 OK", "application/json", &body).await;
                } else {
                    write_resp(&mut socket, "404 Not Found", "application/json", "{}").await;
                }
            });
        }
    });

    let net = NetClient::new(NetClientConfig {
        retry: RetryConfig {
            max_retries: 0,
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();

    let cfg = SoundCloudProviderConfig {
        web_base_url: origin.clone(),
        api_base_url: origin.clone(),
        ..Default::default()
    };
    let provider =
        SoundCloudProvider::with_cached_client_id(net, cfg, Some(VALID_CLIENT_ID.to_owned()));

    let resolved = provider
        .resolve_stream("555111", QualityPreference::High)
        .await
        .unwrap();
    assert_eq!(resolved.codec, AudioCodec::Mp3);
    assert!(matches!(resolved.source, StreamSource::Progressive { .. }));
}
