//! Shared `reqwest` HTTP client (`rustls` + `ring`, HTTP/2) with per-provider resilience.

use std::sync::Once;
use std::time::Duration;

use bytes::Bytes;
use dore_domain::{ProviderError, ProviderKind, SecretToken};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header::AUTHORIZATION};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig, CircuitStateSnapshot};
use crate::rate_limit::{RateLimitConfig, TokenBucketRateLimiter};
use crate::redact::{redact_url_str, scrub_sensitive_text};
use crate::retry::{Idempotency, RetryConfig};
use crate::status::{map_http_status, map_reqwest_error};

static INSTALL_RING_PROVIDER: Once = Once::new();

fn ensure_ring_crypto_provider() {
    INSTALL_RING_PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Errors occurring during [`NetClient`] initialization (e.g. malformed proxy URL).
#[derive(Debug, thiserror::Error)]
pub enum NetInitError {
    /// Invalid HTTP/HTTPS proxy URL configured by the user.
    #[error("некорректный адрес прокси: {0}")]
    InvalidProxy(String),

    /// Failed to construct underlying `reqwest::Client`.
    #[error("не удалось инициализировать HTTP-клиент: {0}")]
    BuildFailed(String),
}

/// Timeout profile applied to an outbound [`NetRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeoutKind {
    /// Standard API metadata / control call (`15s` architecture default).
    #[default]
    Api,
    /// Media stream / audio chunk transfer (`30s` architecture default).
    StreamChunk,
    /// Explicit per-request timeout override (e.g. `2.5s` search deadline).
    Custom(Duration),
}

/// Configuration for [`NetClient`] timeouts, retries, per-provider limits, and optional proxy.
#[derive(Debug, Clone)]
pub struct NetClientConfig {
    /// TCP + TLS connection establishment timeout (architecture section 2.1: `5s`).
    pub connect_timeout: Duration,
    /// Total deadline for standard API requests (architecture section 2.1: `15s`).
    pub request_timeout: Duration,
    /// Total deadline for audio chunk/stream requests (architecture section 2.1: `30s`).
    pub stream_chunk_timeout: Duration,
    /// Default `User-Agent` header sent when a request does not override it.
    pub user_agent: String,
    /// Optional HTTP(S) proxy URL (`http://host:port` or `socks5://...` if enabled).
    pub proxy_url: Option<String>,
    /// Retry backoff policy for idempotent requests.
    pub retry: RetryConfig,
    /// Circuit-breaker thresholds applied per provider.
    pub circuit_breaker: CircuitBreakerConfig,
    /// Rate-limiter parameters for Yandex Music.
    pub yandex_rate_limit: RateLimitConfig,
    /// Rate-limiter parameters for SoundCloud.
    pub soundcloud_rate_limit: RateLimitConfig,
}

impl Default for NetClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(15),
            stream_chunk_timeout: Duration::from_secs(30),
            user_agent: format!("Dore/{}", env!("CARGO_PKG_VERSION")),
            proxy_url: None,
            retry: RetryConfig::default(),
            circuit_breaker: CircuitBreakerConfig::default(),
            yandex_rate_limit: RateLimitConfig::default(),
            soundcloud_rate_limit: RateLimitConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
enum AuthScheme {
    /// `Authorization: OAuth <secret>` (Yandex Music API).
    OAuth(SecretToken),
    /// `Authorization: Bearer <secret>`.
    Bearer(SecretToken),
}

impl AuthScheme {
    fn token(&self) -> &SecretToken {
        match self {
            Self::OAuth(tok) | Self::Bearer(tok) => tok,
        }
    }

    fn to_header_value(&self) -> Result<HeaderValue, ProviderError> {
        let formatted = match self {
            Self::OAuth(tok) => format!("OAuth {}", tok.expose_secret()),
            Self::Bearer(tok) => format!("Bearer {}", tok.expose_secret()),
        };
        HeaderValue::from_str(&formatted).map_err(|_| ProviderError::Unauthorized)
    }
}

#[derive(Debug, Clone)]
enum RequestBody {
    Empty,
    Form(Vec<(String, String)>),
    Bytes {
        data: Bytes,
        content_type: &'static str,
    },
}

/// Outbound HTTP request descriptor tagged with its target [`ProviderKind`].
#[derive(Debug, Clone)]
pub struct NetRequest {
    provider: ProviderKind,
    method: Method,
    url: String,
    query: Vec<(String, String)>,
    headers: HeaderMap,
    auth: Option<AuthScheme>,
    body: RequestBody,
    idempotency: Idempotency,
    timeout_kind: TimeoutKind,
    defer_circuit_success: bool,
    bypass_circuit_breaker: bool,
}

impl NetRequest {
    /// Creates a new request for `provider`, `method`, and `url`.
    #[must_use]
    pub fn new(provider: ProviderKind, method: Method, url: impl Into<String>) -> Self {
        Self {
            provider,
            method,
            url: url.into(),
            query: Vec::new(),
            headers: HeaderMap::new(),
            auth: None,
            body: RequestBody::Empty,
            idempotency: Idempotency::Auto,
            timeout_kind: TimeoutKind::Api,
            defer_circuit_success: false,
            bypass_circuit_breaker: false,
        }
    }

    /// Shorthand for an idempotent `GET` request.
    #[must_use]
    pub fn get(provider: ProviderKind, url: impl Into<String>) -> Self {
        Self::new(provider, Method::GET, url)
    }

    /// Shorthand for a `POST` request (non-idempotent unless overridden via [`Self::idempotency`]).
    #[must_use]
    pub fn post(provider: ProviderKind, url: impl Into<String>) -> Self {
        Self::new(provider, Method::POST, url)
    }

    /// Appends URL query key-value pairs.
    #[must_use]
    pub fn query<I, K, V>(mut self, pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.query
            .extend(pairs.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    /// Inserts a validated HTTP header.
    #[must_use]
    pub fn header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }

    /// Attaches a Yandex-style `Authorization: OAuth <token>` credential (masked in logs).
    #[must_use]
    pub fn oauth_token(mut self, token: SecretToken) -> Self {
        self.auth = Some(AuthScheme::OAuth(token));
        self
    }

    /// Attaches a standard `Authorization: Bearer <token>` credential (masked in logs).
    #[must_use]
    pub fn bearer_token(mut self, token: SecretToken) -> Self {
        self.auth = Some(AuthScheme::Bearer(token));
        self
    }

    /// Attaches an `application/x-www-form-urlencoded` body.
    #[must_use]
    pub fn form<I, K, V>(mut self, pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.body = RequestBody::Form(
            pairs
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        );
        self
    }

    /// Serializes `payload` as an `application/json` request body.
    pub fn json_body<T: Serialize>(mut self, payload: &T) -> Result<Self, ProviderError> {
        let encoded = serde_json::to_vec(payload)
            .map_err(|err| ProviderError::Network(format!("ошибка сериализации JSON: {err}")))?;
        self.body = RequestBody::Bytes {
            data: Bytes::from(encoded),
            content_type: "application/json",
        };
        Ok(self)
    }

    /// Attaches raw bytes with an explicit `Content-Type`.
    #[must_use]
    pub fn bytes_body(mut self, data: impl Into<Bytes>, content_type: &'static str) -> Self {
        self.body = RequestBody::Bytes {
            data: data.into(),
            content_type,
        };
        self
    }

    /// Overrides the retry idempotency classification for this request.
    #[must_use]
    pub const fn idempotency(mut self, idempotency: Idempotency) -> Self {
        self.idempotency = idempotency;
        self
    }

    /// Selects the timeout profile for this request.
    #[must_use]
    pub const fn timeout_kind(mut self, timeout_kind: TimeoutKind) -> Self {
        self.timeout_kind = timeout_kind;
        self
    }

    /// Defers circuit-breaker success recording until the caller validates the response body
    /// (calling [`NetClient::record_provider_success`] or [`NetClient::record_provider_failure`]).
    #[must_use]
    pub const fn defer_circuit_success(mut self) -> Self {
        self.defer_circuit_success = true;
        self
    }

    /// Skips per-provider circuit breaker acquisition/recording for this request
    /// (used for speculative prefetch and third-party CDN media segments so a transient
    /// CDN hiccup does not trip the API-level circuit breaker).
    #[must_use]
    pub const fn bypass_circuit_breaker(mut self) -> Self {
        self.bypass_circuit_breaker = true;
        self
    }
}

/// Completed buffered HTTP response returned by [`NetClient::send_bytes`].
#[derive(Debug, Clone)]
pub struct NetResponse {
    /// HTTP status code (`200..=299`).
    pub status: StatusCode,
    /// Response headers.
    pub headers: HeaderMap,
    /// Full response body bytes.
    pub body: Bytes,
}

#[derive(Debug, Clone)]
struct ProviderGuard {
    circuit: CircuitBreaker,
    limiter: TokenBucketRateLimiter,
}

/// Shared resilient HTTP client enforcing timeouts, retries, rate limits, circuit breakers,
/// and strict credential redaction across all providers.
#[derive(Debug, Clone)]
pub struct NetClient {
    http: reqwest::Client,
    config: NetClientConfig,
    yandex: ProviderGuard,
    soundcloud: ProviderGuard,
}

impl NetClient {
    /// Initializes a new [`NetClient`] backed by `rustls` + `ring` and HTTP/2.
    pub fn new(config: NetClientConfig) -> Result<Self, NetInitError> {
        ensure_ring_crypto_provider();

        let mut builder = reqwest::Client::builder()
            .use_rustls_tls()
            .http2_adaptive_window(true)
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(60))
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .user_agent(&config.user_agent);

        if let Some(proxy_raw) = &config.proxy_url {
            let trimmed = proxy_raw.trim();
            if !trimmed.is_empty() {
                let proxy = reqwest::Proxy::all(trimmed).map_err(|err| {
                    NetInitError::InvalidProxy(scrub_sensitive_text(&err.to_string(), None))
                })?;
                builder = builder.proxy(proxy);
            }
        }

        let http = builder
            .build()
            .map_err(|err| NetInitError::BuildFailed(err.to_string()))?;

        let yandex = ProviderGuard {
            circuit: CircuitBreaker::new(ProviderKind::Yandex, config.circuit_breaker),
            limiter: TokenBucketRateLimiter::new(config.yandex_rate_limit),
        };
        let soundcloud = ProviderGuard {
            circuit: CircuitBreaker::new(ProviderKind::SoundCloud, config.circuit_breaker),
            limiter: TokenBucketRateLimiter::new(config.soundcloud_rate_limit),
        };

        Ok(Self {
            http,
            config,
            yandex,
            soundcloud,
        })
    }

    /// Returns a read-only snapshot of `provider`'s circuit breaker for `ServiceHealth`.
    #[must_use]
    pub fn circuit_state(&self, provider: ProviderKind) -> CircuitStateSnapshot {
        self.guard_for(provider).circuit.snapshot()
    }

    /// Resets `provider`'s circuit breaker to `Closed` so an explicit user retry probes immediately.
    pub fn reset_circuit_breaker(&self, provider: ProviderKind) {
        self.guard_for(provider).circuit.reset();
    }

    /// Records a provider-level success after body validation for deferred-success requests.
    pub fn record_provider_success(&self, provider: ProviderKind) {
        self.guard_for(provider).circuit.record_external_success();
    }

    /// Records a provider-level failure discovered after HTTP transport (e.g. `ApiChanged` when
    /// SoundCloud's JS bundle scraping or JSON schema parsing fails despite HTTP 200).
    pub fn record_provider_failure(&self, provider: ProviderKind, err: &ProviderError) {
        self.guard_for(provider)
            .circuit
            .record_external_failure(err);
    }

    /// Measures HTTP round-trip latency (in ms) to `url` using a lightweight `HEAD` request
    /// without affecting per-provider circuit breakers or rate limiters.
    /// Any non-5xx HTTP response (including 401/403/404/405) proves the server is reachable.
    pub async fn probe_endpoint(&self, url: &str, timeout: Duration) -> Result<u64, ProviderError> {
        let started = std::time::Instant::now();
        let fut = async {
            match self.http.head(url).timeout(timeout).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_server_error() {
                        Err(ProviderError::ServerError {
                            status: status.as_u16(),
                            message: status.canonical_reason().unwrap_or("HTTP error").to_owned(),
                        })
                    } else {
                        Ok(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX))
                    }
                }
                Err(err) => Err(map_reqwest_error(&err, None)),
            }
        };

        tokio::time::timeout(timeout, fut)
            .await
            .unwrap_or(Err(ProviderError::Timeout))
    }

    /// Executes `request`, buffering the full response body within the request deadline,
    /// retrying transient failures on idempotent requests, and translating HTTP errors into [`ProviderError`].
    pub async fn send_bytes(&self, request: NetRequest) -> Result<NetResponse, ProviderError> {
        let guard = self.guard_for(request.provider);
        let permit = if request.bypass_circuit_breaker {
            None
        } else {
            Some(guard.circuit.acquire()?)
        };

        let secret = request.auth.as_ref().map(AuthScheme::token);
        let safe_url = redact_url_str(&request.url, secret);
        let is_idempotent = request.idempotency.allows_retry(&request.method);
        let deadline = self.resolve_timeout(request.timeout_kind);

        let mut attempt: u32 = 0;
        loop {
            guard.limiter.acquire().await;

            tracing::debug!(
                provider = %request.provider,
                method = %request.method,
                url = %safe_url,
                attempt,
                "sending HTTP request"
            );

            let outcome = self.execute_buffered_once(&request, deadline, secret).await;

            match outcome {
                Ok(resp) => {
                    tracing::debug!(
                        provider = %request.provider,
                        method = %request.method,
                        url = %safe_url,
                        status = resp.status.as_u16(),
                        bytes = resp.body.len(),
                        "HTTP request succeeded"
                    );
                    if let Some(permit) = permit {
                        if request.defer_circuit_success {
                            permit.finish_deferred();
                        } else {
                            permit.record_success();
                        }
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    if let Some(delay) = self.config.retry.next_delay(attempt, is_idempotent, &err)
                    {
                        tracing::warn!(
                            provider = %request.provider,
                            method = %request.method,
                            url = %safe_url,
                            attempt,
                            retry_in_ms = delay.as_millis(),
                            error = %err,
                            "transient HTTP failure; scheduling retry"
                        );
                        tokio::time::sleep(delay).await;
                        attempt = attempt.saturating_add(1);
                        continue;
                    }

                    tracing::warn!(
                        provider = %request.provider,
                        method = %request.method,
                        url = %safe_url,
                        attempts = attempt.saturating_add(1),
                        error = %err,
                        "HTTP request failed"
                    );
                    if let Some(permit) = permit {
                        permit.record_failure(&err);
                    }
                    return Err(err);
                }
            }
        }
    }

    /// Executes `request` and deserializes the JSON body into `T`, mapping schema/parse
    /// mismatches into [`ProviderError::ApiChanged`].
    pub async fn send_json<T: DeserializeOwned>(
        &self,
        request: NetRequest,
    ) -> Result<T, ProviderError> {
        let secret = request.auth.as_ref().map(AuthScheme::token).cloned();
        let safe_url = redact_url_str(&request.url, secret.as_ref());
        let provider = request.provider;

        let resp = self.send_bytes(request.defer_circuit_success()).await?;
        match serde_json::from_slice::<T>(&resp.body) {
            Ok(parsed) => {
                self.record_provider_success(provider);
                Ok(parsed)
            }
            Err(err) => {
                let scrubbed = scrub_sensitive_text(&err.to_string(), secret.as_ref());
                tracing::warn!(
                    provider = %provider,
                    url = %safe_url,
                    error = %scrubbed,
                    "failed to deserialize provider JSON payload"
                );
                let mapped = ProviderError::ApiChanged(scrubbed);
                self.record_provider_failure(provider, &mapped);
                Err(mapped)
            }
        }
    }

    /// Opens a streaming HTTP response (for progressive `Range` chunks or media downloads),
    /// validating status headers before returning the `reqwest::Response` stream.
    pub async fn open_stream(
        &self,
        mut request: NetRequest,
    ) -> Result<reqwest::Response, ProviderError> {
        if matches!(request.timeout_kind, TimeoutKind::Api) {
            request.timeout_kind = TimeoutKind::StreamChunk;
        }

        let guard = self.guard_for(request.provider);
        let permit = if request.bypass_circuit_breaker {
            None
        } else {
            Some(guard.circuit.acquire()?)
        };

        let secret = request.auth.as_ref().map(AuthScheme::token);
        let safe_url = redact_url_str(&request.url, secret);
        let is_idempotent = request.idempotency.allows_retry(&request.method);
        let deadline = self.resolve_timeout(request.timeout_kind);

        let mut attempt: u32 = 0;
        loop {
            guard.limiter.acquire().await;

            let outcome = self.open_stream_once(&request, deadline, secret).await;
            match outcome {
                Ok(resp) => {
                    if let Some(permit) = permit {
                        permit.record_success();
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    if let Some(delay) = self.config.retry.next_delay(attempt, is_idempotent, &err)
                    {
                        tracing::warn!(
                            provider = %request.provider,
                            method = %request.method,
                            url = %safe_url,
                            attempt,
                            retry_in_ms = delay.as_millis(),
                            error = %err,
                            "transient stream open failure; scheduling retry"
                        );
                        tokio::time::sleep(delay).await;
                        attempt = attempt.saturating_add(1);
                        continue;
                    }

                    tracing::warn!(
                        provider = %request.provider,
                        method = %request.method,
                        url = %safe_url,
                        attempts = attempt.saturating_add(1),
                        error = %err,
                        "stream open failed"
                    );
                    if let Some(permit) = permit {
                        permit.record_failure(&err);
                    }
                    return Err(err);
                }
            }
        }
    }

    fn guard_for(&self, provider: ProviderKind) -> &ProviderGuard {
        match provider {
            ProviderKind::Yandex => &self.yandex,
            ProviderKind::SoundCloud | ProviderKind::Local => &self.soundcloud,
        }
    }

    fn resolve_timeout(&self, kind: TimeoutKind) -> Duration {
        match kind {
            TimeoutKind::Api => self.config.request_timeout,
            TimeoutKind::StreamChunk => self.config.stream_chunk_timeout,
            TimeoutKind::Custom(dur) => dur,
        }
    }

    fn build_reqwest(
        &self,
        request: &NetRequest,
        timeout: Duration,
    ) -> Result<reqwest::RequestBuilder, ProviderError> {
        let mut builder = self
            .http
            .request(request.method.clone(), &request.url)
            .timeout(timeout);

        if !request.query.is_empty() {
            builder = builder.query(&request.query);
        }

        if !request.headers.is_empty() {
            builder = builder.headers(request.headers.clone());
        }

        if let Some(auth) = &request.auth {
            let header_val = auth.to_header_value()?;
            builder = builder.header(AUTHORIZATION, header_val);
        }

        builder = match &request.body {
            RequestBody::Empty => builder,
            RequestBody::Form(pairs) => builder.form(pairs),
            RequestBody::Bytes { data, content_type } => builder
                .header(http::header::CONTENT_TYPE, *content_type)
                .body(data.clone()),
        };

        Ok(builder)
    }

    async fn execute_buffered_once(
        &self,
        request: &NetRequest,
        deadline: Duration,
        secret: Option<&SecretToken>,
    ) -> Result<NetResponse, ProviderError> {
        let builder = self.build_reqwest(request, deadline)?;

        let fut = async {
            let response = builder
                .send()
                .await
                .map_err(|err| map_reqwest_error(&err, secret))?;

            let status = response.status();
            let headers = response.headers().clone();

            let body = response
                .bytes()
                .await
                .map_err(|err| map_reqwest_error(&err, secret))?;

            if !status.is_success() {
                let snippet = String::from_utf8_lossy(&body);
                return Err(map_http_status(status, &headers, &snippet, secret));
            }

            Ok(NetResponse {
                status,
                headers,
                body,
            })
        };

        tokio::time::timeout(deadline, fut)
            .await
            .unwrap_or(Err(ProviderError::Timeout))
    }

    async fn open_stream_once(
        &self,
        request: &NetRequest,
        deadline: Duration,
        secret: Option<&SecretToken>,
    ) -> Result<reqwest::Response, ProviderError> {
        let builder = self.build_reqwest(request, deadline)?;

        let fut = async {
            let response = builder
                .send()
                .await
                .map_err(|err| map_reqwest_error(&err, secret))?;

            let status = response.status();
            if !status.is_success() {
                let headers = response.headers().clone();
                let snippet_bytes = response.bytes().await.unwrap_or_default();
                let snippet = String::from_utf8_lossy(&snippet_bytes);
                return Err(map_http_status(status, &headers, &snippet, secret));
            }

            Ok(response)
        };

        tokio::time::timeout(deadline, fut)
            .await
            .unwrap_or(Err(ProviderError::Timeout))
    }
}
