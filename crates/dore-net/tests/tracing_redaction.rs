#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Dedicated integration test verifying global `tracing` subscriber output never leaks
//! `SecretToken` headers, URL query tokens, or HMAC signatures across retries and errors.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dore_domain::{ProviderKind, SecretToken};
use dore_net::{NetClient, NetClientConfig, NetRequest, RedactingWriter, RetryConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.0.lock().unwrap();
        guard.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn global_tracing_never_leaks_tokens_or_signatures_on_requests_and_errors() {
    let log_buf = Arc::new(Mutex::new(Vec::new()));
    let buf_for_sub = Arc::clone(&log_buf);

    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .without_time()
        .with_ansi(false)
        .with_writer(move || RedactingWriter::new(SharedBuffer(Arc::clone(&buf_for_sub))))
        .finish();

    tracing::subscriber::set_global_default(subscriber).unwrap();

    let raw_oauth_secret = "y0_AgAAAAB_LiveSecretToken_DoNotLeak_999";
    let raw_hmac_sign = "hmac_sha256_signature_secret_777";

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let body = "error near token y0_AgAAAAB_LiveSecretToken_DoNotLeak_999";
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let cfg = NetClientConfig {
        retry: RetryConfig {
            max_retries: 1,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(20),
            max_retry_after: Duration::from_secs(1),
            jitter_ratio: 0.0,
        },
        ..Default::default()
    };

    let client = NetClient::new(cfg).unwrap();
    let secret = SecretToken::new(raw_oauth_secret).unwrap();
    let sensitive_url = format!(
        "http://{addr}/get-file-info?trackId=42&oauth_token={raw_oauth_secret}&sign={raw_hmac_sign}"
    );

    let _ = client
        .send_bytes(NetRequest::get(ProviderKind::Yandex, sensitive_url).oauth_token(secret))
        .await;

    let captured = String::from_utf8(log_buf.lock().unwrap().clone()).unwrap();
    assert!(
        captured.contains("sending HTTP request"),
        "expected debug trace in logs: {captured}"
    );
    assert!(
        captured.contains("HTTP request failed"),
        "expected failure warning in logs: {captured}"
    );
    assert!(
        !captured.contains(raw_oauth_secret),
        "OAuth token leaked into tracing output: {captured}"
    );
    assert!(
        !captured.contains(raw_hmac_sign),
        "HMAC signature leaked into tracing output: {captured}"
    );
    assert!(captured.contains("[REDACTED]"));
}
