//! Per-provider circuit breaker isolating degraded upstream services.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dore_domain::{ProviderError, ProviderKind};

/// Configuration for a provider's [`CircuitBreaker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CircuitBreakerConfig {
    /// Consecutive provider-level failures required to open the circuit (architecture default: `5`).
    pub failure_threshold: u32,
    /// Cooldown duration while open before allowing a half-open probe request (architecture default: `30s`).
    pub open_cooldown: Duration,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            open_cooldown: Duration::from_secs(30),
        }
    }
}

/// Read-only snapshot of a [`CircuitBreaker`] state for health reporting (`ServiceHealth`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitStateSnapshot {
    /// Operating normally with `consecutive_failures` below threshold.
    Closed {
        /// Consecutive transient/provider failures observed so far.
        consecutive_failures: u32,
    },
    /// Circuit is tripped; requests fail fast with [`ProviderError::CircuitOpen`].
    Open {
        /// Remaining time until a half-open probe is allowed.
        remaining: Duration,
    },
    /// Cooldown elapsed; a single probe request is allowed to test recovery.
    HalfOpen,
}

#[derive(Debug)]
enum State {
    Closed { consecutive_failures: u32 },
    Open { opened_at: Instant },
    HalfOpen { probe_in_flight: bool },
}

/// Thread-safe, cancellation-safe 3-state circuit breaker for a single [`ProviderKind`].
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    provider: ProviderKind,
    config: CircuitBreakerConfig,
    inner: Arc<Mutex<State>>,
}

impl CircuitBreaker {
    /// Creates a new closed [`CircuitBreaker`] for `provider`.
    #[must_use]
    pub fn new(provider: ProviderKind, config: CircuitBreakerConfig) -> Self {
        Self {
            provider,
            config,
            inner: Arc::new(Mutex::new(State::Closed {
                consecutive_failures: 0,
            })),
        }
    }

    /// Records a post-HTTP provider success (completing a deferred-success request after HTML/JSON
    /// parsing succeeded).
    pub fn record_external_success(&self) {
        self.on_success(false);
    }

    /// Records a post-HTTP provider failure (such as `ProviderError::ApiChanged` when HTML/JSON
    /// parsing fails despite an HTTP 200 response) against this circuit breaker.
    pub fn record_external_failure(&self, err: &ProviderError) {
        self.on_failure(err);
    }

    /// Immediately resets the circuit breaker back to `Closed` with zero failures
    /// (used when the user explicitly clicks Retry or after proxy reconfiguration).
    pub fn reset(&self) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = State::Closed {
            consecutive_failures: 0,
        };
        tracing::info!(provider = %self.provider, "circuit breaker manually reset to closed");
    }

    /// Inspects the current circuit state without mutating probe state.
    #[must_use]
    pub fn snapshot(&self) -> CircuitStateSnapshot {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        match *guard {
            State::Closed {
                consecutive_failures,
            } => CircuitStateSnapshot::Closed {
                consecutive_failures,
            },
            State::Open { opened_at } => {
                let elapsed = opened_at.elapsed();
                if elapsed >= self.config.open_cooldown {
                    CircuitStateSnapshot::HalfOpen
                } else {
                    CircuitStateSnapshot::Open {
                        remaining: self.config.open_cooldown.saturating_sub(elapsed),
                    }
                }
            }
            State::HalfOpen { .. } => CircuitStateSnapshot::HalfOpen,
        }
    }

    /// Acquires permission to execute an outbound request, returning [`ProviderError::CircuitOpen`]
    /// if the breaker is currently open or a half-open probe is already in flight.
    pub fn acquire(&self) -> Result<CircuitPermit, ProviderError> {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        match *guard {
            State::Closed { .. } => Ok(CircuitPermit {
                breaker: self.clone(),
                is_probe: false,
                completed: false,
            }),
            State::Open { opened_at } => {
                if opened_at.elapsed() >= self.config.open_cooldown {
                    *guard = State::HalfOpen {
                        probe_in_flight: true,
                    };
                    tracing::info!(
                        provider = %self.provider,
                        "circuit breaker entering half-open state for probe request"
                    );
                    Ok(CircuitPermit {
                        breaker: self.clone(),
                        is_probe: true,
                        completed: false,
                    })
                } else {
                    Err(ProviderError::CircuitOpen)
                }
            }
            State::HalfOpen { probe_in_flight } => {
                if probe_in_flight {
                    Err(ProviderError::CircuitOpen)
                } else {
                    *guard = State::HalfOpen {
                        probe_in_flight: true,
                    };
                    Ok(CircuitPermit {
                        breaker: self.clone(),
                        is_probe: true,
                        completed: false,
                    })
                }
            }
        }
    }

    fn on_success(&self, was_probe: bool) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        if was_probe || matches!(*guard, State::HalfOpen { .. }) {
            tracing::info!(
                provider = %self.provider,
                "circuit breaker probe succeeded; closing circuit"
            );
        }
        *guard = State::Closed {
            consecutive_failures: 0,
        };
    }

    fn on_failure(&self, err: &ProviderError) {
        if !err.counts_toward_circuit_breaker() {
            // Domain-level outcomes (404, 401, Region) prove the upstream API is reachable.
            self.on_success(false);
            return;
        }

        let threshold = self.config.failure_threshold.max(1);
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        match *guard {
            State::Closed {
                consecutive_failures,
            } => {
                let next = consecutive_failures.saturating_add(1);
                if next >= threshold {
                    *guard = State::Open {
                        opened_at: Instant::now(),
                    };
                    tracing::warn!(
                        provider = %self.provider,
                        consecutive_failures = next,
                        cooldown_ms = self.config.open_cooldown.as_millis(),
                        "circuit breaker opened due to consecutive failures"
                    );
                } else {
                    *guard = State::Closed {
                        consecutive_failures: next,
                    };
                }
            }
            State::HalfOpen { .. } | State::Open { .. } => {
                *guard = State::Open {
                    opened_at: Instant::now(),
                };
                tracing::warn!(
                    provider = %self.provider,
                    cooldown_ms = self.config.open_cooldown.as_millis(),
                    "circuit breaker probe failed; re-opening circuit"
                );
            }
        }
    }

    fn release_aborted_probe(&self) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        if matches!(
            *guard,
            State::HalfOpen {
                probe_in_flight: true
            }
        ) {
            *guard = State::HalfOpen {
                probe_in_flight: false,
            };
        }
    }
}

/// RAII guard for an in-flight request through a [`CircuitBreaker`].
///
/// If the owning async task is cancelled before calling [`CircuitPermit::record_success`] or
/// [`CircuitPermit::record_failure`], `Drop` releases any half-open probe lock so the breaker
/// never deadlocks in `HalfOpen`.
#[derive(Debug)]
pub struct CircuitPermit {
    breaker: CircuitBreaker,
    is_probe: bool,
    completed: bool,
}

impl CircuitPermit {
    /// Marks the request as succeeded, resetting consecutive failures (and closing a half-open breaker).
    pub fn record_success(mut self) {
        self.completed = true;
        self.breaker.on_success(self.is_probe);
    }

    /// Marks transport complete while deferring semantic success/failure to the caller
    /// (so an HTTP 200 whose HTML/JSON fails to parse does not wipe `consecutive_failures`).
    pub fn finish_deferred(mut self) {
        self.completed = true;
        if self.is_probe {
            self.breaker.release_aborted_probe();
        }
    }

    /// Records the final error of a request (after retries have been exhausted).
    pub fn record_failure(mut self, err: &ProviderError) {
        self.completed = true;
        self.breaker.on_failure(err);
    }
}

impl Drop for CircuitPermit {
    fn drop(&mut self) {
        if !self.completed && self.is_probe {
            self.breaker.release_aborted_probe();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_after_threshold_and_recovers_via_half_open_probe() {
        let cb = CircuitBreaker::new(
            ProviderKind::SoundCloud,
            CircuitBreakerConfig {
                failure_threshold: 3,
                open_cooldown: Duration::from_millis(30),
            },
        );

        for _ in 0..3 {
            let permit = cb.acquire().unwrap();
            permit.record_failure(&ProviderError::Timeout);
        }

        assert!(matches!(cb.snapshot(), CircuitStateSnapshot::Open { .. }));
        assert_eq!(cb.acquire().unwrap_err(), ProviderError::CircuitOpen);

        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(cb.snapshot(), CircuitStateSnapshot::HalfOpen);

        let probe = cb.acquire().unwrap();
        // Concurrent request while probe is in flight is rejected
        assert_eq!(cb.acquire().unwrap_err(), ProviderError::CircuitOpen);

        probe.record_success();
        assert_eq!(
            cb.snapshot(),
            CircuitStateSnapshot::Closed {
                consecutive_failures: 0
            }
        );
    }

    #[test]
    fn dropped_probe_permit_does_not_deadlock_half_open_state() {
        let cb = CircuitBreaker::new(
            ProviderKind::Yandex,
            CircuitBreakerConfig {
                failure_threshold: 1,
                open_cooldown: Duration::from_millis(10),
            },
        );

        cb.acquire()
            .unwrap()
            .record_failure(&ProviderError::Timeout);
        std::thread::sleep(Duration::from_millis(15));

        {
            let _cancelled_probe = cb.acquire().unwrap();
            // Simulate task cancellation by dropping `_cancelled_probe` without recording outcome
        }

        // Next caller can acquire the probe slot cleanly
        let next_probe = cb.acquire().unwrap();
        next_probe.record_success();
        assert_eq!(
            cb.snapshot(),
            CircuitStateSnapshot::Closed {
                consecutive_failures: 0
            }
        );
    }
}
