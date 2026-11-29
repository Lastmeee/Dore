//! Cancellation-safe async token-bucket rate limiter per provider.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Configuration for a [`TokenBucketRateLimiter`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimitConfig {
    /// Maximum burst capacity in tokens (must be `>= 1.0`).
    pub burst_capacity: f64,
    /// Steady-state refill rate in tokens per second (must be `> 0.0`).
    pub refill_per_sec: f64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            burst_capacity: 12.0,
            refill_per_sec: 6.0,
        }
    }
}

#[derive(Debug)]
struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

/// Async token-bucket rate limiter that never holds a lock across `.await`
/// and does not consume tokens if a waiting task is cancelled.
#[derive(Debug, Clone)]
pub struct TokenBucketRateLimiter {
    capacity: f64,
    refill_per_sec: f64,
    state: Arc<Mutex<BucketState>>,
}

impl TokenBucketRateLimiter {
    /// Creates a new [`TokenBucketRateLimiter`] initialized at full burst capacity.
    #[must_use]
    pub fn new(config: RateLimitConfig) -> Self {
        let capacity = config.burst_capacity.max(1.0);
        let refill_per_sec = if config.refill_per_sec > 0.0 {
            config.refill_per_sec
        } else {
            1.0
        };
        Self {
            capacity,
            refill_per_sec,
            state: Arc::new(Mutex::new(BucketState {
                tokens: capacity,
                last_refill: Instant::now(),
            })),
        }
    }

    /// Waits until 1 token is available and consumes it.
    pub async fn acquire(&self) {
        loop {
            let wait_needed = {
                let mut guard = match self.state.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };

                let now = Instant::now();
                let elapsed = now.duration_since(guard.last_refill).as_secs_f64();
                if elapsed > 0.0 {
                    guard.tokens =
                        (guard.tokens + elapsed * self.refill_per_sec).min(self.capacity);
                    guard.last_refill = now;
                }

                if guard.tokens >= 1.0 {
                    guard.tokens -= 1.0;
                    None
                } else {
                    let deficit = (1.0 - guard.tokens).max(0.0);
                    let secs = (deficit / self.refill_per_sec).max(0.001);
                    Some(Duration::from_secs_f64(secs))
                }
            };

            match wait_needed {
                None => return,
                Some(delay) => tokio::time::sleep(delay).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn allows_burst_and_paces_subsequent_requests() {
        let limiter = TokenBucketRateLimiter::new(RateLimitConfig {
            burst_capacity: 2.0,
            refill_per_sec: 40.0, // 25ms per token
        });

        let start = Instant::now();
        limiter.acquire().await;
        limiter.acquire().await;
        assert!(start.elapsed() < Duration::from_millis(15));

        limiter.acquire().await;
        assert!(start.elapsed() >= Duration::from_millis(18));
    }
}
