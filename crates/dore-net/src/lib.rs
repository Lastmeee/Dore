#![forbid(unsafe_code)]
//! Shared HTTP transport layer: timeouts, retries, circuit breaker, rate limiting, and token redaction.

pub mod circuit_breaker;
pub mod client;
pub mod rate_limit;
pub mod redact;
pub mod retry;
pub mod status;

pub use circuit_breaker::{
    CircuitBreaker, CircuitBreakerConfig, CircuitPermit, CircuitStateSnapshot,
};
pub use client::{NetClient, NetClientConfig, NetInitError, NetRequest, NetResponse, TimeoutKind};
pub use rate_limit::{RateLimitConfig, TokenBucketRateLimiter};
pub use redact::{RedactingWriter, redact_url_str, scrub_sensitive_text};
pub use retry::{Idempotency, RetryConfig};
pub use status::{map_http_status, map_reqwest_error, parse_retry_after};
