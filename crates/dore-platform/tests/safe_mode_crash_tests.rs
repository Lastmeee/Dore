#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Stage D verification for Safe Mode, real-process redacted crash reports, and corrupted settings recovery.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use dore_platform::{
    AppPaths, JsonLoadStatus, StartupCrashTracker, load_json_or_default, save_json_atomic,
};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

const PANIC_CHILD_ENV: &str = "DORE_SAFE_MODE_PANIC_CHILD_ROOT";
const FAKE_SECRET_TOKEN: &str = "y0_AgAAAASuperSecretLeakedToken1234567890";

/// Helper test invoked inside a real OS child process that installs the panic hook,
/// marks startup in progress, and crashes with a secret token in its panic message.
#[test]
fn panic_child_for_safe_mode_test() {
    let Ok(root) = std::env::var(PANIC_CHILD_ENV) else {
        return;
    };
    let paths = AppPaths::in_root(PathBuf::from(root));
    paths.ensure_dirs().unwrap();
    let tracker = StartupCrashTracker::new(paths.startup_state_file(), paths.logs_dir.clone());
    tracker.install_panic_hook();
    let _report = tracker.begin_startup();

    panic!(
        "simulated fatal startup crash Authorization: OAuth {} access_token={}",
        FAKE_SECRET_TOKEN, FAKE_SECRET_TOKEN
    );
}

#[test]
fn two_consecutive_startup_panics_write_redacted_crash_logs_and_activate_safe_mode() {
    let tmp = TempDir::new().unwrap();
    let paths = AppPaths::in_root(tmp.path());
    paths.ensure_dirs().unwrap();
    let exe = std::env::current_exe().unwrap();

    // Crash #1 and Crash #2 in real separate OS processes
    for attempt in 1..=2 {
        let output = Command::new(&exe)
            .args(["--exact", "panic_child_for_safe_mode_test", "--nocapture"])
            .env(PANIC_CHILD_ENV, tmp.path())
            .output()
            .expect("failed spawning panic child process");
        assert!(
            !output.status.success(),
            "crash child #{attempt} must exit non-zero after panic"
        );
    }

    // Launch #3: StartupCrashTracker must activate Safe Mode and expose the redacted crash log!
    let tracker = StartupCrashTracker::new(paths.startup_state_file(), paths.logs_dir.clone());
    let report3 = tracker.begin_startup();
    assert!(report3.safe_mode, "2 consecutive startup panics must trigger Safe Mode");
    assert_eq!(report3.consecutive_crashes, 2);
    let crash_path = report3
        .previous_crash_report
        .expect("crash report path must be reported on launch after panic");
    assert!(crash_path.exists());

    let contents = fs::read_to_string(&crash_path).unwrap();
    assert!(contents.contains("Dore Crash Report"));
    assert!(contents.contains("Backtrace:"));
    assert!(
        !contents.contains(FAKE_SECRET_TOKEN),
        "crash report MUST redact OAuth/access_token secrets! Found raw secret in:\n{contents}"
    );

    // User acknowledges crash report and session stabilizes cleanly
    tracker.acknowledge_crash_report(Some(&crash_path));
    tracker.mark_stable();

    // Launch #4: Normal mode restored AND already-acknowledged crash report does NOT resurface!
    let report4 = tracker.begin_startup();
    assert!(!report4.safe_mode);
    assert_eq!(report4.consecutive_crashes, 0);
    assert!(
        report4.previous_crash_report.is_none(),
        "acknowledged crash report must not repeatedly prompt on future clean launches"
    );
    tracker.mark_stable();
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct DummySettings {
    quality: String,
    cache_mb: u32,
}

impl Default for DummySettings {
    fn default() -> Self {
        Self {
            quality: "lossless".to_owned(),
            cache_mb: 2048,
        }
    }
}

#[test]
fn corrupted_json_and_binary_settings_are_quarantined_and_recovered() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("settings.json");

    // 1. Truncated / broken JSON
    fs::write(&path, "{ \"quality\": \"high\", \"cache_mb\": ").unwrap();
    let (loaded, status) = load_json_or_default::<DummySettings>(&path);
    assert_eq!(loaded, DummySettings::default());
    assert!(matches!(
        status,
        JsonLoadStatus::RecoveredCorrupted {
            quarantined_to: Some(_),
            ..
        }
    ));
    assert!(!path.exists(), "corrupted JSON should be moved to quarantine");

    // 2. Non-UTF8 binary garbage corruption (e.g. disk/power corruption)
    fs::write(&path, [0xFFu8, 0xFE, 0x00, 0x80, 0x99, 0xAA]).unwrap();
    let (loaded2, status2) = load_json_or_default::<DummySettings>(&path);
    assert_eq!(loaded2, DummySettings::default());
    assert!(matches!(
        status2,
        JsonLoadStatus::RecoveredCorrupted {
            quarantined_to: Some(_),
            ..
        }
    ));
    assert!(
        !path.exists(),
        "non-UTF8 corrupted settings file should also be quarantined"
    );

    // 3. Partial JSON with missing fields upgrades gracefully via `#[serde(default)]`
    fs::write(&path, "{ \"quality\": \"high\" }").unwrap();
    let (loaded3, status3) = load_json_or_default::<DummySettings>(&path);
    assert_eq!(status3, JsonLoadStatus::Loaded);
    assert_eq!(loaded3.quality, "high");
    assert_eq!(loaded3.cache_mb, 2048);

    // 4. Atomic save round-trip
    save_json_atomic(&path, &loaded3).unwrap();
    let (loaded4, status4) = load_json_or_default::<DummySettings>(&path);
    assert_eq!(status4, JsonLoadStatus::Loaded);
    assert_eq!(loaded4, loaded3);
}
