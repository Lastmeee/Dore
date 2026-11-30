//! Single-instance application lock (architecture section 2.6).
//!
//! Ensures only one Dore desktop instance runs per user session. On secondary launch,
//! reports [`SingleInstanceOutcome::AlreadyRunning`] so the new process can exit cleanly
//! instead of competing over audio devices or SQLite locks.

use single_instance::SingleInstance;

/// Default cross-platform mutex/lock identifier for Dore Desktop.
pub const DEFAULT_INSTANCE_ID: &str = "app.dore.desktop.single-instance";

/// Active OS lock proving this process is the primary Dore instance.
pub struct SingleInstanceGuard {
    _lock: SingleInstance,
}

/// Outcome of attempting to acquire the single-instance lock.
pub enum SingleInstanceOutcome {
    /// This process holds the exclusive single-instance lock.
    Primary(SingleInstanceGuard),
    /// Another Dore instance is already running.
    AlreadyRunning,
    /// OS lock could not be created; degraded gracefully so startup is not blocked.
    Unavailable(String),
}

/// Acquires the OS single-instance lock for `app_id`.
#[must_use]
pub fn acquire_single_instance(app_id: &str) -> SingleInstanceOutcome {
    match SingleInstance::new(app_id) {
        Ok(lock) => {
            if lock.is_single() {
                SingleInstanceOutcome::Primary(SingleInstanceGuard { _lock: lock })
            } else {
                SingleInstanceOutcome::AlreadyRunning
            }
        }
        Err(err) => {
            tracing::warn!(
                app_id,
                error = %err,
                "single-instance lock unavailable; continuing startup"
            );
            SingleInstanceOutcome::Unavailable(err.to_string())
        }
    }
}
