//! Retry policy with exponential backoff, random jitter, idempotency rules, and `Retry-After`.

use std::time::Duration;

use dore_domain::ProviderError;
use http::Method;
use rand::Rng;

/// Request idempotency classification governing whether transient failures may be retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Idempotency {
    /// Automatic by HTTP method: `GET`, `HEAD`, and `OPTIONS` are retried; mutating methods are not.
    #[default]
    Auto,
    /// Explicitly safe to retry on transient failures (e.g. read-only `POST /tracks` batch lookup).
    Idempotent,
    /// Never retried under any circumstance.
    NonIdempotent,
}

impl Idempotency {
    /// Resolves whether a request with `method` is eligible for automatic retries.
    #[must_use]
    pub fn allows_retry(self, method: &Method) -> bool {
        match self {
            Self::Auto => matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS),
            Self::Idempotent => true,
            Self::NonIdempotent => false,
        }
    }
}

/// Configuration for exponential backoff retries on idempotent requests.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetryConfig {
    /// Maximum number of retry attempts after the initial attempt (default: `3`, i.e. up to 4 attempts total).
    pub max_retries: u32,
    /// Initial backoff delay before the first retry (default: `250ms`).
    pub base_delay: Duration,
    /// Upper cap on computed exponential backoff delay (default: `5s`).
    pub max_delay: Duration,
    /// Maximum `Retry-After` server delay we are willing to sleep through before failing fast (default: `15s`).
    pub max_retry_after: Duration,
    /// Symmetric random jitter fraction in `0.0..=1.0` applied to exponential delays (default: `0.25`).
    pub jitter_ratio: f64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(5),
            max_retry_after: Duration::from_secs(15),
            jitter_ratio: 0.25,
        }
    }
}

impl RetryConfig {
    /// Determines whether to retry after failed `attempt` (`0`-indexed) and returns the sleep duration.
    #[must_use]
    pub fn next_delay(
        &self,
        attempt: u32,
        is_idempotent: bool,
        err: &ProviderError,
    ) -> Option<Duration> {
        if !is_idempotent || attempt >= self.max_retries || !err.is_retryable() {
            return None;
        }

        if let ProviderError::RateLimited {
            retry_after: Some(server_delay),
        } = err
        {
            if *server_delay > self.max_retry_after {
                return None;
            }
            return Some(*server_delay);
        }

        let shift = attempt.min(16);
        let factor = 1u32 << shift;
        let raw_exp = self.base_delay.saturating_mul(factor).min(self.max_delay);

        let jitter_clamped = self.jitter_ratio.clamp(0.0, 1.0);
        if jitter_clamped == 0.0 {
            return Some(raw_exp);
        }

        let mut rng = rand::rng();
        let min_mult = 1.0 - jitter_clamped;
        let max_mult = 1.0 + jitter_clamped;
        let mult = rng.random_range(min_mult..=max_mult);
        let jittered_secs = (raw_exp.as_secs_f64() * mult).max(0.0);

        Some(Duration::from_secs_f64(jittered_secs).min(self.max_delay))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_idempotency_max_retries_and_retry_after_bounds() {
        let cfg = RetryConfig {
            max_retries: 2,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(2),
            max_retry_after: Duration::from_secs(5),
            jitter_ratio: 0.0,
        };

        assert!(Idempotency::Auto.allows_retry(&Method::GET));
        assert!(!Idempotency::Auto.allows_retry(&Method::POST));
        assert!(Idempotency::Idempotent.allows_retry(&Method::POST));

        // Non-idempotent never retries
        assert_eq!(cfg.next_delay(0, false, &ProviderError::Timeout), None);

        // Deterministic exponential sequence when jitter = 0
        assert_eq!(
            cfg.next_delay(0, true, &ProviderError::Timeout),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            cfg.next_delay(1, true, &ProviderError::Timeout),
            Some(Duration::from_millis(200))
        );
        assert_eq!(cfg.next_delay(2, true, &ProviderError::Timeout), None);

        // Honors Retry-After within max_retry_after, rejects excessive Retry-After
        assert_eq!(
            cfg.next_delay(
                0,
                true,
                &ProviderError::RateLimited {
                    retry_after: Some(Duration::from_secs(3))
                }
            ),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            cfg.next_delay(
                0,
                true,
                &ProviderError::RateLimited {
                    retry_after: Some(Duration::from_secs(30))
                }
            ),
            None
        );
    }
}
