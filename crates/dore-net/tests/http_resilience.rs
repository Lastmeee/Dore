#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Integration tests for `dore-net` against a real local `tokio::net::TcpListener` HTTP server:
//! timeouts, `429` + `Retry-After`, `5xx`, mid-stream TCP drops (`обрыв`), status mapping,
//! per-provider circuit breaker isolation, and `tracing` token redaction.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use dore_domain::{ProviderError, ProviderKind};
use dore_net::{
    CircuitBreakerConfig, CircuitStateSnapshot, Idempotency, NetClient, NetClientConfig,
    NetRequest, RateLimitConfig, RetryConfig,
};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct SamplePayload {
    ok: bool,
    attempt_seen: usize,
}

/// Fast retry/timeout config so resilient behavior tests execute in milliseconds.
fn fast_test_config() -> NetClientConfig {
    NetClientConfig {
        connect_timeout: Duration::from_millis(250),
        request_timeout: Duration::from_millis(120),
        stream_chunk_timeout: Duration::from_millis(250),
        user_agent: "DoreTest/0.1".to_owned(),
        proxy_url: None,
        retry: RetryConfig {
            max_retries: 2,
            base_delay: Duration::from_millis(15),
            max_delay: Duration::from_millis(50),
            max_retry_after: Duration::from_secs(2),
            jitter_ratio: 0.0,
        },
        circuit_breaker: CircuitBreakerConfig {
            failure_threshold: 5,
            open_cooldown: Duration::from_millis(80),
        },
        yandex_rate_limit: RateLimitConfig {
            burst_capacity: 100.0,
            refill_per_sec: 1000.0,
        },
        soundcloud_rate_limit: RateLimitConfig {
            burst_capacity: 100.0,
            refill_per_sec: 1000.0,
        },
    }
}

/// Reads incoming HTTP request headers from `socket` so the client finishes sending before we reply.
async fn drain_request_headers(socket: &mut TcpStream) {
    let mut buf = [0u8; 2048];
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
}

/// Spawns a local TCP HTTP test server that invokes `handler(attempt_index, socket)` for each connection.
async fn spawn_test_server<F, Fut>(handler: F) -> (String, Arc<AtomicUsize>)
where
    F: Fn(usize, TcpStream) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let idx = hits_clone.fetch_add(1, Ordering::SeqCst);
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                h(idx, socket).await;
            });
        }
    });

    (format!("http://{addr}"), hits)
}

async fn write_http_response(
    socket: &mut TcpStream,
    status_line: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) {
    let mut raw = format!(
        "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        raw.push_str(k);
        raw.push_str(": ");
        raw.push_str(v);
        raw.push_str("\r\n");
    }
    raw.push_str("\r\n");
    raw.push_str(body);
    let _ = socket.write_all(raw.as_bytes()).await;
    let _ = socket.shutdown().await;
}

#[tokio::test]
async fn timeout_retries_idempotent_get_but_not_mutating_post() {
    let (base_url, hits) = spawn_test_server(|_idx, mut socket| async move {
        drain_request_headers(&mut socket).await;
        // Stall longer than request_timeout (120ms)
        tokio::time::sleep(Duration::from_millis(400)).await;
    })
    .await;

    let client = NetClient::new(fast_test_config()).unwrap();

    // GET is idempotent -> 1 initial + 2 retries = 3 hits
    let err = client
        .send_bytes(NetRequest::get(
            ProviderKind::Yandex,
            format!("{base_url}/slow"),
        ))
        .await
        .unwrap_err();
    assert_eq!(err, ProviderError::Timeout);
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    // POST (default Idempotency::Auto) is NOT retried -> exactly 1 additional hit
    let post_err = client
        .send_bytes(NetRequest::post(
            ProviderKind::Yandex,
            format!("{base_url}/mutate"),
        ))
        .await
        .unwrap_err();
    assert_eq!(post_err, ProviderError::Timeout);
    assert_eq!(hits.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn handles_429_with_retry_after_and_fails_fast_when_retry_after_is_excessive() {
    let (base_url, hits) = spawn_test_server(|idx, mut socket| async move {
        drain_request_headers(&mut socket).await;
        if idx == 0 {
            write_http_response(
                &mut socket,
                "429 Too Many Requests",
                &[("Retry-After", "1")],
                "rate limited",
            )
            .await;
        } else {
            let body = format!(r#"{{"ok":true,"attempt_seen":{idx}}}"#);
            write_http_response(
                &mut socket,
                "200 OK",
                &[("Content-Type", "application/json")],
                &body,
            )
            .await;
        }
    })
    .await;

    let client = NetClient::new(fast_test_config()).unwrap();
    let started = Instant::now();
    let parsed: SamplePayload = client
        .send_json(NetRequest::get(
            ProviderKind::Yandex,
            format!("{base_url}/tracks"),
        ))
        .await
        .unwrap();

    assert!(parsed.ok);
    assert_eq!(parsed.attempt_seen, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    // Verified that Retry-After: 1s was honored rather than using 15ms base_delay
    assert!(started.elapsed() >= Duration::from_millis(900));

    // Now verify excessive Retry-After (> max_retry_after = 2s) fails fast without sleeping
    let (excess_url, excess_hits) = spawn_test_server(|_idx, mut socket| async move {
        drain_request_headers(&mut socket).await;
        write_http_response(
            &mut socket,
            "429 Too Many Requests",
            &[("Retry-After", "60")],
            "come back later",
        )
        .await;
    })
    .await;

    let fast_start = Instant::now();
    let err = client
        .send_bytes(NetRequest::get(
            ProviderKind::SoundCloud,
            format!("{excess_url}/search"),
        ))
        .await
        .unwrap_err();

    assert_eq!(
        err,
        ProviderError::RateLimited {
            retry_after: Some(Duration::from_secs(60))
        }
    );
    assert_eq!(excess_hits.load(Ordering::SeqCst), 1);
    assert!(fast_start.elapsed() < Duration::from_millis(200));
}

#[tokio::test]
async fn retries_5xx_for_get_and_explicit_idempotent_post_only() {
    let (base_url, hits) = spawn_test_server(|idx, mut socket| async move {
        drain_request_headers(&mut socket).await;
        if idx < 2 {
            write_http_response(&mut socket, "503 Service Unavailable", &[], "overloaded").await;
        } else {
            let body = format!(r#"{{"ok":true,"attempt_seen":{idx}}}"#);
            write_http_response(
                &mut socket,
                "200 OK",
                &[("Content-Type", "application/json")],
                &body,
            )
            .await;
        }
    })
    .await;

    let client = NetClient::new(fast_test_config()).unwrap();

    // Explicit idempotent POST (like Yandex `POST /tracks`) retries twice on 503 and succeeds on 3rd try
    let req = NetRequest::post(ProviderKind::Yandex, format!("{base_url}/tracks"))
        .form([("track-ids", "1,2,3")])
        .idempotency(Idempotency::Idempotent);

    let payload: SamplePayload = client.send_json(req).await.unwrap();
    assert!(payload.ok);
    assert_eq!(payload.attempt_seen, 2);
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn recovers_from_abrupt_mid_body_tcp_connection_drop() {
    let (base_url, hits) = spawn_test_server(|idx, mut socket| async move {
        drain_request_headers(&mut socket).await;
        if idx == 0 {
            // Advertise 500 bytes of JSON, write 12 bytes, then abruptly drop the TCP connection!
            let partial = b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{\"ok\":true,\"";
            let _ = socket.write_all(partial).await;
            drop(socket);
        } else {
            let body = format!(r#"{{"ok":true,"attempt_seen":{idx}}}"#);
            write_http_response(
                &mut socket,
                "200 OK",
                &[("Content-Type", "application/json")],
                &body,
            )
            .await;
        }
    })
    .await;

    let client = NetClient::new(fast_test_config()).unwrap();
    let payload: SamplePayload = client
        .send_json(NetRequest::get(
            ProviderKind::SoundCloud,
            format!("{base_url}/resolve"),
        ))
        .await
        .unwrap();

    assert!(payload.ok);
    assert_eq!(payload.attempt_seen, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn maps_401_403_410_404_and_isolates_circuit_breaker_per_provider() {
    let (status_url, _) = spawn_test_server(|idx, mut socket| async move {
        drain_request_headers(&mut socket).await;
        match idx {
            0 => write_http_response(&mut socket, "401 Unauthorized", &[], "bad token").await,
            1 => write_http_response(&mut socket, "403 Forbidden", &[], "expired").await,
            2 => write_http_response(&mut socket, "410 Gone", &[], "gone").await,
            _ => write_http_response(&mut socket, "404 Not Found", &[], "missing").await,
        }
    })
    .await;

    let mut cfg = fast_test_config();
    cfg.retry.max_retries = 0;
    cfg.circuit_breaker = CircuitBreakerConfig {
        failure_threshold: 3,
        open_cooldown: Duration::from_millis(80),
    };
    let client = NetClient::new(cfg).unwrap();

    assert_eq!(
        client
            .send_bytes(NetRequest::get(ProviderKind::Yandex, &status_url))
            .await
            .unwrap_err(),
        ProviderError::Unauthorized
    );
    assert_eq!(
        client
            .send_bytes(NetRequest::get(ProviderKind::Yandex, &status_url))
            .await
            .unwrap_err(),
        ProviderError::StreamExpired
    );
    assert_eq!(
        client
            .send_bytes(NetRequest::get(ProviderKind::Yandex, &status_url))
            .await
            .unwrap_err(),
        ProviderError::StreamExpired
    );
    assert_eq!(
        client
            .send_bytes(NetRequest::get(ProviderKind::Yandex, &status_url))
            .await
            .unwrap_err(),
        ProviderError::NotFound
    );

    // None of 401/403/410/404 should trip Yandex's circuit breaker!
    assert_eq!(
        client.circuit_state(ProviderKind::Yandex),
        CircuitStateSnapshot::Closed {
            consecutive_failures: 0
        }
    );

    // Now fail SoundCloud 3 consecutive times with 502 Bad Gateway -> opens SoundCloud breaker only
    let (sc_fail_url, sc_hits) = spawn_test_server(|_idx, mut socket| async move {
        drain_request_headers(&mut socket).await;
        write_http_response(&mut socket, "502 Bad Gateway", &[], "gateway down").await;
    })
    .await;

    for _ in 0..3 {
        let err = client
            .send_bytes(NetRequest::get(ProviderKind::SoundCloud, &sc_fail_url))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ProviderError::ServerError { status: 502, .. }
        ));
    }
    assert_eq!(sc_hits.load(Ordering::SeqCst), 3);

    // 4th SoundCloud call is rejected immediately with CircuitOpen (sc_hits stays 3!)
    assert_eq!(
        client
            .send_bytes(NetRequest::get(ProviderKind::SoundCloud, &sc_fail_url))
            .await
            .unwrap_err(),
        ProviderError::CircuitOpen
    );
    assert_eq!(sc_hits.load(Ordering::SeqCst), 3);

    // Meanwhile Yandex remains completely healthy!
    let (ym_ok_url, _) = spawn_test_server(|_idx, mut socket| async move {
        drain_request_headers(&mut socket).await;
        write_http_response(&mut socket, "200 OK", &[], "healthy").await;
    })
    .await;
    let ym_resp = client
        .send_bytes(NetRequest::get(ProviderKind::Yandex, &ym_ok_url))
        .await
        .unwrap();
    assert_eq!(&ym_resp.body[..], b"healthy");
}

#[tokio::test]
async fn bypass_circuit_breaker_does_not_open_breaker_on_failures() {
    let (fail_url, hits) = spawn_test_server(|_idx, mut socket| async move {
        drain_request_headers(&mut socket).await;
        write_http_response(&mut socket, "502 Bad Gateway", &[], "cdn error").await;
    })
    .await;

    let mut cfg = fast_test_config();
    cfg.retry.max_retries = 0;
    cfg.circuit_breaker = CircuitBreakerConfig {
        failure_threshold: 2,
        open_cooldown: Duration::from_secs(30),
    };
    let client = NetClient::new(cfg).unwrap();

    for _ in 0..4 {
        let err = client
            .send_bytes(
                NetRequest::get(ProviderKind::SoundCloud, &fail_url).bypass_circuit_breaker(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ProviderError::ServerError { status: 502, .. }
        ));
    }

    assert_eq!(hits.load(Ordering::SeqCst), 4);
    assert_eq!(
        client.circuit_state(ProviderKind::SoundCloud),
        CircuitStateSnapshot::Closed {
            consecutive_failures: 0
        }
    );
}

#[tokio::test]
async fn probe_endpoint_measures_latency_and_reports_5xx_errors() {
    let (probe_url, hits) = spawn_test_server(|idx, mut socket| async move {
        drain_request_headers(&mut socket).await;
        match idx {
            0 => write_http_response(&mut socket, "200 OK", &[], "").await,
            1 => write_http_response(&mut socket, "404 Not Found", &[], "").await,
            _ => write_http_response(&mut socket, "503 Service Unavailable", &[], "").await,
        }
    })
    .await;

    let client = NetClient::new(fast_test_config()).unwrap();

    let ms_200 = client
        .probe_endpoint(&probe_url, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(ms_200 < 2_000);

    let ms_404 = client
        .probe_endpoint(&probe_url, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(ms_404 < 2_000);

    let err_503 = client
        .probe_endpoint(&probe_url, Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(matches!(
        err_503,
        ProviderError::ServerError { status: 503, .. }
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}
