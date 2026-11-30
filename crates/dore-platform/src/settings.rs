//! Atomic JSON persistence for user settings and startup state (architecture section 2.5).
//!
//! Writes go to `<file>.tmp`, flush to disk (`sync_all`), and atomically rename over the target file
//! so power loss never leaves a half-written JSON file. Corrupted files fall back to defaults with
//! a warning instead of crashing.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Outcome of loading a JSON settings file at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonLoadStatus {
    /// Loaded cleanly from disk.
    Loaded,
    /// File did not exist yet; returned defaults.
    Missing,
    /// File existed but was invalid JSON; quarantined and reset to defaults.
    RecoveredCorrupted {
        /// Human-readable error summary.
        reason: String,
        /// Optional path where the unreadable file was quarantined.
        quarantined_to: Option<PathBuf>,
    },
}

/// Loads `T` from `path`, gracefully falling back to `T::default()` if missing or corrupted.
#[must_use]
pub fn load_json_or_default<T>(path: &Path) -> (T, JsonLoadStatus)
where
    T: DeserializeOwned + Default,
{
    if !path.exists() {
        return (T::default(), JsonLoadStatus::Missing);
    }

    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            let quarantined = quarantine_corrupt_json(path);
            tracing::warn!(
                path = %path.display(),
                quarantined = ?quarantined,
                error = %err,
                "failed reading JSON file (possibly binary/corrupted); quarantined and using defaults"
            );
            return (
                T::default(),
                JsonLoadStatus::RecoveredCorrupted {
                    reason: err.to_string(),
                    quarantined_to: quarantined,
                },
            );
        }
    };

    match serde_json::from_str::<T>(&raw) {
        Ok(parsed) => (parsed, JsonLoadStatus::Loaded),
        Err(err) => {
            let quarantined = quarantine_corrupt_json(path);
            tracing::warn!(
                path = %path.display(),
                quarantined = ?quarantined,
                error = %err,
                "corrupted JSON settings file quarantined; falling back to defaults"
            );
            (
                T::default(),
                JsonLoadStatus::RecoveredCorrupted {
                    reason: err.to_string(),
                    quarantined_to: quarantined,
                },
            )
        }
    }
}

/// Atomically writes `value` as pretty JSON to `path` using a temporary sibling file + `sync_all` + `rename`.
pub fn save_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let encoded = serde_json::to_vec_pretty(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string()))?;

    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    {
        let mut file = File::create(&tmp_path)?;
        file.write_all(&encoded)?;
        file.sync_all()?;
    }

    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn quarantine_corrupt_json(path: &Path) -> Option<PathBuf> {
    let stamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let mut dest_os = path.as_os_str().to_os_string();
    dest_os.push(format!(".corrupt-{stamp}"));
    let dest = PathBuf::from(dest_os);
    fs::rename(path, &dest).ok().map(|()| dest)
}
