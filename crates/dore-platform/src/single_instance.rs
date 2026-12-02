//! Single-instance application lock (architecture section 2.6).
//!
//! Ensures only one Dore desktop instance runs per user session. On secondary launch,
//! reports [`SingleInstanceOutcome::AlreadyRunning`] so the new process can exit cleanly
//! instead of competing over audio devices or SQLite locks.

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
use single_instance::SingleInstance;

/// Default cross-platform mutex/lock identifier for Dore Desktop.
pub const DEFAULT_INSTANCE_ID: &str = "app.dore.desktop.single-instance";

/// Active OS lock proving this process is the primary Dore instance.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub struct SingleInstanceGuard {
    _lock: SingleInstance,
}

/// Active OS lock placeholder on mobile targets (single-task managed by the OS).
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub struct SingleInstanceGuard;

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
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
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

/// On mobile targets, single-instance semantics are enforced by the OS (`android:launchMode="singleTask"`).
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
#[must_use]
pub fn acquire_single_instance(_app_id: &str) -> SingleInstanceOutcome {
    SingleInstanceOutcome::Primary(SingleInstanceGuard)
}
