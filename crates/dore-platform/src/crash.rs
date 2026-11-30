//! Panic hook crash reports and startup crash counter for Safe Mode (architecture section 2.6).
//!
//! - Captures unhandled panics into redacted `crash-YYYYMMDD-HHMMSS.log` files inside `logs_dir`.
//! - Tracks consecutive startup failures; 2 consecutive startup crashes activate **Safe Mode**
//!   (disabling auto-sync and queue restoration, and prompting cache reset).

use std::backtrace::Backtrace;
use std::fs;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};

use chrono::Utc;
use dore_net::scrub_sensitive_text;
use serde::{Deserialize, Serialize};

use crate::settings::{load_json_or_default, save_json_atomic};

/// Consecutive startup crashes required to trigger Safe Mode (architecture section 2.6).
pub const SAFE_MODE_CRASH_THRESHOLD: u32 = 2;

/// Persistent state tracking startup stability and the most recent unseen crash report.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartupCrashState {
    /// Set to `true` while startup is in progress; reset to `false` once stable or on clean exit.
    #[serde(default)]
    pub startup_in_progress: bool,
    /// Number of consecutive startups that terminated before reaching stability.
    #[serde(default)]
    pub consecutive_startup_crashes: u32,
    /// Path to the latest crash report written by the panic hook, if not yet acknowledged.
    #[serde(default)]
    pub last_crash_report: Option<PathBuf>,
    /// Path to the most recent crash report already acknowledged/dismissed by the user so it is
    /// not re-surfaced on every subsequent launch.
    #[serde(default)]
    pub acknowledged_crash_report: Option<PathBuf>,
}

/// Diagnostics returned when beginning a new application startup sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupReport {
    /// `true` when 2+ consecutive startup crashes occurred and Safe Mode must be activated.
    pub safe_mode: bool,
    /// Consecutive startup crash count observed on launch.
    pub consecutive_crashes: u32,
    /// Path to a crash report from a previous run (if any) so UI can offer opening it.
    pub previous_crash_report: Option<PathBuf>,
}

/// Manages startup crash tracking and clean shutdown / stabilization markers.
#[derive(Debug, Clone)]
pub struct StartupCrashTracker {
    state_path: PathBuf,
    logs_dir: PathBuf,
}

impl StartupCrashTracker {
    /// Creates a new tracker storing state at `state_path` and writing crash reports to `logs_dir`.
    #[must_use]
    pub fn new(state_path: PathBuf, logs_dir: PathBuf) -> Self {
        Self {
            state_path,
            logs_dir,
        }
    }

    /// Begins a startup cycle: detects whether the previous launch crashed early, activates
    /// Safe Mode at `>= 2` consecutive crashes, and marks `startup_in_progress = true`.
    #[must_use]
    pub fn begin_startup(&self) -> StartupReport {
        let (mut state, _) = load_json_or_default::<StartupCrashState>(&self.state_path);

        if state.startup_in_progress {
            state.consecutive_startup_crashes =
                state.consecutive_startup_crashes.saturating_add(1);
        }

        let safe_mode = state.consecutive_startup_crashes >= SAFE_MODE_CRASH_THRESHOLD;
        let latest_on_disk = find_latest_crash_report(&self.logs_dir);
        let candidate = state
            .last_crash_report
            .clone()
            .filter(|p| p.exists())
            .or(latest_on_disk);
        let previous_crash_report = candidate.filter(|p| {
            state
                .acknowledged_crash_report
                .as_ref()
                .is_none_or(|ack| ack != p)
        });

        let report = StartupReport {
            safe_mode,
            consecutive_crashes: state.consecutive_startup_crashes,
            previous_crash_report,
        };

        state.startup_in_progress = true;
        if let Err(err) = save_json_atomic(&self.state_path, &state) {
            tracing::warn!(
                path = %self.state_path.display(),
                error = %err,
                "failed saving startup crash state"
            );
        }

        report
    }

    /// Marks the current run as stable (resets crash counter and `startup_in_progress`),
    /// while preserving `acknowledged_crash_report` so dismissed reports stay dismissed.
    pub fn mark_stable(&self) {
        let (prev, _) = load_json_or_default::<StartupCrashState>(&self.state_path);
        let state = StartupCrashState {
            startup_in_progress: false,
            consecutive_startup_crashes: 0,
            last_crash_report: None,
            acknowledged_crash_report: prev
                .acknowledged_crash_report
                .or(prev.last_crash_report)
                .or_else(|| find_latest_crash_report(&self.logs_dir)),
        };
        if let Err(err) = save_json_atomic(&self.state_path, &state) {
            tracing::warn!(
                path = %self.state_path.display(),
                error = %err,
                "failed persisting stable startup marker"
            );
        }
    }

    /// Marks a specific crash report as acknowledged so future launches do not prompt for it again.
    pub fn acknowledge_crash_report(&self, report_path: Option<&Path>) {
        let (mut state, _) = load_json_or_default::<StartupCrashState>(&self.state_path);
        let ack = report_path
            .map(Path::to_path_buf)
            .or_else(|| state.last_crash_report.clone())
            .or_else(|| find_latest_crash_report(&self.logs_dir));
        state.last_crash_report = None;
        state.acknowledged_crash_report = ack;
        if let Err(err) = save_json_atomic(&self.state_path, &state) {
            tracing::warn!(
                path = %self.state_path.display(),
                error = %err,
                "failed persisting crash report acknowledgement"
            );
        }
    }

    /// Installs the global panic hook that writes redacted crash reports into `logs_dir`
    /// while chaining to the existing panic hook (preserving `panic = "unwind"` for Supervisor).
    pub fn install_panic_hook(&self) {
        let logs_dir = self.logs_dir.clone();
        let state_path = self.state_path.clone();
        let previous = std::panic::take_hook();

        std::panic::set_hook(Box::new(move |info| {
            if let Some(report_path) = write_crash_report(&logs_dir, info) {
                let (mut state, _) = load_json_or_default::<StartupCrashState>(&state_path);
                state.last_crash_report = Some(report_path);
                let _ = save_json_atomic(&state_path, &state);
            }
            previous(info);
        }));
    }
}

/// Formats and writes a single redacted crash report file into `logs_dir`.
pub fn write_crash_report(logs_dir: &Path, info: &PanicHookInfo<'_>) -> Option<PathBuf> {
    let _ = fs::create_dir_all(logs_dir);
    let stamp = Utc::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    let report_path = logs_dir.join(format!("crash-{stamp}.log"));

    let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    };
    let location = info.location().map_or_else(
        || "unknown location".to_owned(),
        |loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()),
    );
    let thread_name = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_owned();
    let backtrace = Backtrace::force_capture();

    let raw_report = format!(
        "Dore Crash Report\n\
         Timestamp (UTC): {}\n\
         Version: {}\n\
         OS: {} ({})\n\
         Thread: {}\n\
         Location: {}\n\
         Panic: {}\n\n\
         Backtrace:\n{}\n",
        Utc::now().to_rfc3339(),
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        thread_name,
        location,
        payload,
        backtrace
    );

    let sanitized = scrub_sensitive_text(&raw_report, None);
    fs::write(&report_path, sanitized).ok()?;
    Some(report_path)
}

/// Finds the newest `crash-*.log` file in `logs_dir`, if any exists.
#[must_use]
pub fn find_latest_crash_report(logs_dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(logs_dir).ok()?;
    let mut reports: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with("crash-") && name.ends_with(".log"))
        })
        .collect();
    reports.sort();
    reports.pop()
}
