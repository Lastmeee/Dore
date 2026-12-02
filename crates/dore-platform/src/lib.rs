//! OS integration abstractions: SMTC / MPRIS2 media controls, OS `keyring` with memory fallback,
//! cross-platform directories, atomic JSON settings, rotating redacted logs, single-instance lock,
//! panic crash reports, and Safe Mode startup crash tracking.
// Note: `unsafe_code` is set to `deny` via workspace lints (rather than `forbid`) to allow
// documented OS handle interop if ever required, per architecture section 2.1.

pub mod crash;
pub mod discord_rpc;
pub mod keyring_store;
pub mod logging;
pub mod media_controls;
pub mod paths;
pub mod settings;
pub mod single_instance;

pub use crash::{
    SAFE_MODE_CRASH_THRESHOLD, StartupCrashState, StartupCrashTracker, StartupReport,
    find_latest_crash_report, write_crash_report,
};
pub use discord_rpc::{DEFAULT_DISCORD_CLIENT_ID, DiscordActivity, DiscordRpcHandle};
pub use keyring_store::{
    CLI_KEYRING_SERVICE, CredentialStore, DESKTOP_KEYRING_SERVICE, TokenSaveOutcome,
    YANDEX_TOKEN_ACCOUNT,
};
pub use logging::{
    LOG_FILE_PREFIX, LOG_RETENTION_DAYS, LoggingGuard, init_rotating_logging, prune_expired_logs,
};
pub use media_controls::{
    MediaControlCommand, MediaPlaybackState, MediaTrackMetadata, PlatformMediaControls,
};
pub use paths::AppPaths;
pub use settings::{JsonLoadStatus, load_json_or_default, save_json_atomic};
pub use single_instance::{
    DEFAULT_INSTANCE_ID, SingleInstanceGuard, SingleInstanceOutcome, acquire_single_instance,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use dore_domain::SecretToken;
    use serde::{Deserialize, Serialize};
    use tempfile::TempDir;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    fn atomic_settings_save_load_and_corrupt_recovery() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("settings.json");

        let (initial, status) = load_json_or_default::<DummySettings>(&file);
        assert_eq!(status, JsonLoadStatus::Missing);
        assert_eq!(initial, DummySettings::default());

        let custom = DummySettings {
            quality: "high".to_owned(),
            cache_mb: 4096,
        };
        save_json_atomic(&file, &custom).unwrap();
        // Overwrite existing atomically on Windows
        let custom2 = DummySettings {
            quality: "economy".to_owned(),
            cache_mb: 512,
        };
        save_json_atomic(&file, &custom2).unwrap();

        let (loaded, load_status) = load_json_or_default::<DummySettings>(&file);
        assert_eq!(load_status, JsonLoadStatus::Loaded);
        assert_eq!(loaded, custom2);

        // Corrupt the settings file and verify graceful fallback + quarantine
        std::fs::write(&file, "{broken json").unwrap();
        let (recovered, rec_status) = load_json_or_default::<DummySettings>(&file);
        assert_eq!(recovered, DummySettings::default());
        assert!(matches!(
            rec_status,
            JsonLoadStatus::RecoveredCorrupted {
                quarantined_to: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn startup_crash_counter_triggers_safe_mode_after_two_consecutive_crashes() {
        let tmp = TempDir::new().unwrap();
        let paths = AppPaths::in_root(tmp.path());
        paths.ensure_dirs().unwrap();
        let tracker = StartupCrashTracker::new(paths.startup_state_file(), paths.logs_dir.clone());

        // Launch 1 (crashes before mark_stable)
        let r1 = tracker.begin_startup();
        assert!(!r1.safe_mode);
        assert_eq!(r1.consecutive_crashes, 0);

        // Launch 2 (1 crash detected; crashes again before mark_stable)
        let r2 = tracker.begin_startup();
        assert!(!r2.safe_mode);
        assert_eq!(r2.consecutive_crashes, 1);

        // Launch 3 (2 consecutive crashes -> Safe Mode!)
        let r3 = tracker.begin_startup();
        assert!(r3.safe_mode);
        assert_eq!(r3.consecutive_crashes, 2);

        // Once stabilized, next launch returns to normal mode
        tracker.mark_stable();
        let r4 = tracker.begin_startup();
        assert!(!r4.safe_mode);
        assert_eq!(r4.consecutive_crashes, 0);
    }

    #[test]
    fn credential_store_memory_fallback_works_without_os_keyring() {
        let store = CredentialStore::memory_only(None);
        assert!(store.is_memory_only());

        let tok = SecretToken::new("y0_AgAAAABtest_token_value").unwrap();
        let outcome = store.save_yandex_token(&tok);
        assert!(!outcome.persisted_in_os);
        assert!(outcome.warning.is_some());

        let loaded = store.load_yandex_token().unwrap();
        assert_eq!(loaded.expose_secret(), tok.expose_secret());

        store.delete_yandex_token().unwrap();
        assert!(store.load_yandex_token().is_none());
    }

    #[test]
    fn media_controls_degrade_safely_without_hwnd() {
        let controls = PlatformMediaControls::try_new(None, |_| {});
        #[cfg(target_os = "windows")]
        assert!(!controls.is_active());
        // Calling setters on disabled or active controls must be a safe no-op
        controls.set_metadata(&MediaTrackMetadata::default());
        controls.set_playback(MediaPlaybackState::Stopped);
    }

    #[test]
    fn single_instance_lock_prevents_second_primary() {
        let unique_id = format!("app.dore.test.{}", std::process::id());
        let first = acquire_single_instance(&unique_id);
        assert!(matches!(first, SingleInstanceOutcome::Primary(_)));

        let second = acquire_single_instance(&unique_id);
        assert!(matches!(second, SingleInstanceOutcome::AlreadyRunning));

        drop(first);
    }
}
