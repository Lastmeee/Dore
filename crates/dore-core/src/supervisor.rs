//! Service supervisor with panic interception (`JoinError::is_panic`), exponential backoff restarts
//! (`1s -> 2s -> 4s ... -> 60s`), and live subsystem health reporting (architecture section 2.2).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::contract::SubsystemHealth;

/// Initial restart delay after a supervised service exits unexpectedly or panics (`1s`).
pub const INITIAL_BACKOFF: Duration = Duration::from_secs(1);

/// Maximum restart backoff ceiling (`60s`, architecture section 2.2).
pub const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Continuous healthy runtime duration after which exponential backoff resets back to [`INITIAL_BACKOFF`].
pub const BACKOFF_RESET_AFTER: Duration = Duration::from_secs(60);

/// Status notification emitted whenever a supervised service transitions health state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatusEvent {
    /// Logical service name (e.g. `"library-sync"`, `"feedback-sender"`, `"audio-watchdog"`).
    pub service_name: String,
    /// Current health state.
    pub health: SubsystemHealth,
    /// Total restarts recorded for this service so far.
    pub restart_count: u64,
}

/// Callback invoked on supervised service health transitions.
pub type HealthCallback = Arc<dyn Fn(ServiceStatusEvent) + Send + Sync>;

/// Factory closure producing a fresh service future on startup and on every supervised restart.
pub type ServiceFactory =
    Arc<dyn Fn(CancellationToken) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Computes exponential backoff duration for zero-based `attempt` (`1, 2, 4, 8, 16, 32, 60s`).
#[must_use]
pub fn compute_backoff(attempt: u32, initial: Duration, max: Duration) -> Duration {
    let shift = attempt.min(10);
    let factor = 1u32 << shift;
    initial.saturating_mul(factor).min(max)
}

/// Manages a collection of long-lived background `tokio` services with automatic panic recovery.
pub struct Supervisor {
    shutdown: CancellationToken,
    initial_backoff: Duration,
    max_backoff: Duration,
    on_health: Option<HealthCallback>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    restarts: Arc<Mutex<HashMap<String, Arc<AtomicU64>>>>,
}

impl Supervisor {
    /// Creates a new [`Supervisor`] using architecture defaults (`1s -> 60s` backoff).
    #[must_use]
    pub fn new(on_health: Option<HealthCallback>) -> Self {
        Self::with_backoff(INITIAL_BACKOFF, MAX_BACKOFF, on_health)
    }

    /// Creates a [`Supervisor`] with custom backoff timings (handy for fast deterministic tests).
    #[must_use]
    pub fn with_backoff(
        initial_backoff: Duration,
        max_backoff: Duration,
        on_health: Option<HealthCallback>,
    ) -> Self {
        Self {
            shutdown: CancellationToken::new(),
            initial_backoff,
            max_backoff,
            on_health,
            tasks: Mutex::new(Vec::new()),
            restarts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Returns a child [`CancellationToken`] cancelled when [`Self::shutdown`] is invoked.
    #[must_use]
    pub fn cancellation_token(&self) -> CancellationToken {
        self.shutdown.child_token()
    }

    /// Spawns a supervised background service. If the task panics (`JoinError::is_panic`) or exits
    /// unexpectedly before shutdown, logs the failure, notifies `on_health`, waits with exponential
    /// backoff, and restarts it cleanly.
    pub async fn spawn_service<F, Fut>(&self, name: impl Into<String>, factory: F)
    where
        F: Fn(CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let service_name = name.into();
        let boxed_factory: ServiceFactory = Arc::new(move |token| Box::pin(factory(token)));

        let counter = {
            let mut guard = self.restarts.lock().await;
            guard
                .entry(service_name.clone())
                .or_insert_with(|| Arc::new(AtomicU64::new(0)))
                .clone()
        };

        let shutdown = self.shutdown.child_token();
        let initial_backoff = self.initial_backoff;
        let max_backoff = self.max_backoff;
        let on_health = self.on_health.clone();

        let monitor = tokio::spawn(async move {
            let mut consecutive_failures: u32 = 0;

            loop {
                if shutdown.is_cancelled() {
                    break;
                }

                let started = Instant::now();
                let child_token = shutdown.child_token();
                let handle = tokio::spawn((boxed_factory)(child_token));

                let join_res = handle.await;
                if shutdown.is_cancelled() {
                    break;
                }

                // Reset backoff if service stayed up stably for BACKOFF_RESET_AFTER
                if started.elapsed() >= BACKOFF_RESET_AFTER {
                    consecutive_failures = 0;
                }

                let reason = match join_res {
                    Ok(()) => "сервис неожиданно завершился".to_owned(),
                    Err(join_err) if join_err.is_panic() => {
                        tracing::error!(
                            service = %service_name,
                            error = %join_err,
                            "supervised service panicked; scheduling restart"
                        );
                        "аварийный перезапуск после паники".to_owned()
                    }
                    Err(join_err) => {
                        tracing::warn!(
                            service = %service_name,
                            error = %join_err,
                            "supervised service aborted; scheduling restart"
                        );
                        format!("перезапуск ({join_err})")
                    }
                };

                let total_restarts = counter.fetch_add(1, Ordering::AcqRel).saturating_add(1);
                let delay = compute_backoff(consecutive_failures, initial_backoff, max_backoff);
                consecutive_failures = consecutive_failures.saturating_add(1);

                if let Some(cb) = &on_health {
                    cb(ServiceStatusEvent {
                        service_name: service_name.clone(),
                        health: SubsystemHealth::Degraded(format!(
                            "{service_name}: {reason} (повтор через {} с)",
                            delay.as_secs().max(1)
                        )),
                        restart_count: total_restarts,
                    });
                }

                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(delay) => {}
                }

                if let Some(cb) = &on_health {
                    cb(ServiceStatusEvent {
                        service_name: service_name.clone(),
                        health: SubsystemHealth::Ready,
                        restart_count: total_restarts,
                    });
                }
            }
        });

        self.tasks.lock().await.push(monitor);
    }

    /// Returns total restarts observed for `service_name`.
    pub async fn restart_count(&self, service_name: &str) -> u64 {
        let guard = self.restarts.lock().await;
        guard
            .get(service_name)
            .map_or(0, |c| c.load(Ordering::Acquire))
    }

    /// Gracefully cancels all supervised tasks.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn backoff_follows_exponential_schedule_capped_at_60s() {
        assert_eq!(compute_backoff(0, INITIAL_BACKOFF, MAX_BACKOFF), Duration::from_secs(1));
        assert_eq!(compute_backoff(1, INITIAL_BACKOFF, MAX_BACKOFF), Duration::from_secs(2));
        assert_eq!(compute_backoff(2, INITIAL_BACKOFF, MAX_BACKOFF), Duration::from_secs(4));
        assert_eq!(compute_backoff(5, INITIAL_BACKOFF, MAX_BACKOFF), Duration::from_secs(32));
        assert_eq!(compute_backoff(6, INITIAL_BACKOFF, MAX_BACKOFF), Duration::from_secs(60));
        assert_eq!(compute_backoff(12, INITIAL_BACKOFF, MAX_BACKOFF), Duration::from_secs(60));
    }

    #[tokio::test]
    async fn supervisor_catches_task_panic_and_restarts_service() {
        let runs = Arc::new(AtomicUsize::new(0));
        let degraded_events = Arc::new(AtomicUsize::new(0));
        let degraded_cb = Arc::clone(&degraded_events);

        let supervisor = Supervisor::with_backoff(
            Duration::from_millis(20),
            Duration::from_millis(80),
            Some(Arc::new(move |ev| {
                if matches!(ev.health, SubsystemHealth::Degraded(_)) {
                    degraded_cb.fetch_add(1, Ordering::AcqRel);
                }
            })),
        );

        let runs_bg = Arc::clone(&runs);
        supervisor
            .spawn_service("panic-worker", move |cancel| {
                let runs_inner = Arc::clone(&runs_bg);
                async move {
                    let n = runs_inner.fetch_add(1, Ordering::AcqRel);
                    if n == 0 {
                        panic!("simulated background service panic");
                    }
                    cancel.cancelled().await;
                }
            })
            .await;

        // Wait until the service has restarted cleanly after panicking on run #0
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while runs.load(Ordering::Acquire) < 2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        assert!(runs.load(Ordering::Acquire) >= 2);
        assert_eq!(supervisor.restart_count("panic-worker").await, 1);
        assert!(degraded_events.load(Ordering::Acquire) >= 1);
        supervisor.shutdown();
    }
}
