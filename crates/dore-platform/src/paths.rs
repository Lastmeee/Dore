//! Cross-platform application directory resolution via `directories` (architecture sections 11 & 14).

use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;

/// Resolved filesystem paths used by Dore across Windows and Linux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    /// Configuration directory (`settings.json`, `startup_state.json`).
    pub config_dir: PathBuf,
    /// Persistent application data directory (`dore.db`, `backups/`, `quarantine/`).
    pub data_dir: PathBuf,
    /// Disk chunk cache directory (`audio_cache/`).
    pub cache_dir: PathBuf,
    /// Rotating log files and crash reports directory.
    pub logs_dir: PathBuf,
}

impl AppPaths {
    /// Resolves OS-standard directories for Dore via `directories::ProjectDirs`
    /// (honoring `DORE_ANDROID_DATA_DIR` / `DORE_DATA_ROOT` when explicitly set).
    #[must_use]
    pub fn resolve() -> Self {
        if let Some(root) = std::env::var_os("DORE_ANDROID_DATA_DIR")
            && !root.is_empty()
        {
            return Self::from_root(PathBuf::from(root));
        }

        if let Some(root) = std::env::var_os("DORE_DATA_ROOT")
            && !root.is_empty()
        {
            return Self::from_root(PathBuf::from(root));
        }

        #[cfg(target_os = "android")]
        {
            if let Some(android_root) = detect_android_files_dir() {
                return Self::from_root(android_root);
            }
            return Self::from_root(std::env::temp_dir().join("dore"));
        }

        #[cfg(not(target_os = "android"))]
        if let Some(proj) = ProjectDirs::from("app", "dore", "dore") {
            let config_dir = proj.config_dir().to_path_buf();
            let data_dir = proj.data_dir().to_path_buf();
            let cache_dir = proj.cache_dir().to_path_buf();
            let logs_dir = proj.data_local_dir().join("logs");
            return Self {
                config_dir,
                data_dir,
                cache_dir,
                logs_dir,
            };
        }

        // Fallback if OS home directory environment is completely unavailable
        let base = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(".dore");
        Self::in_root(&base)
    }

    /// Creates a self-contained [`AppPaths`] rooted inside `root` (alias for [`Self::in_root`]).
    #[must_use]
    pub fn from_root(root: PathBuf) -> Self {
        Self::in_root(root)
    }

    /// Creates a self-contained [`AppPaths`] rooted inside `root` (useful for tests & portable runs).
    #[must_use]
    pub fn in_root(root: impl AsRef<Path>) -> Self {
        let base = root.as_ref();
        Self {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
            cache_dir: base.join("cache"),
            logs_dir: base.join("logs"),
        }
    }

    /// Ensures all application directories exist on disk.
    pub fn ensure_dirs(&self) -> Result<(), std::io::Error> {
        fs::create_dir_all(&self.config_dir)?;
        fs::create_dir_all(&self.data_dir)?;
        fs::create_dir_all(&self.cache_dir)?;
        fs::create_dir_all(&self.logs_dir)?;
        Ok(())
    }

    /// Path to the JSON user settings file (`settings.json`).
    #[must_use]
    pub fn settings_file(&self) -> PathBuf {
        self.config_dir.join("settings.json")
    }

    /// Path to the startup crash-counter state file (`startup_state.json`).
    #[must_use]
    pub fn startup_state_file(&self) -> PathBuf {
        self.config_dir.join("startup_state.json")
    }

    /// Path to the encrypted audio chunk disk cache directory.
    #[must_use]
    pub fn audio_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("audio_cache")
    }

    /// Path to the SQLite database file (`dore.db`).
    #[must_use]
    pub fn database_file(&self) -> PathBuf {
        self.data_dir.join("dore.db")
    }
}

#[cfg(target_os = "android")]
fn detect_android_files_dir() -> Option<PathBuf> {
    let raw = fs::read("/proc/self/cmdline").ok()?;
    let pkg_bytes = raw.split(|&b| b == 0).next()?;
    let pkg = std::str::from_utf8(pkg_bytes).ok()?.trim();
    if pkg.is_empty() || !pkg.contains('.') || pkg.contains('/') {
        return None;
    }
    let files_dir = PathBuf::from("/data/data").join(pkg).join("files");
    if fs::create_dir_all(&files_dir).is_ok() {
        Some(files_dir)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_root_builds_expected_subdirectories() {
        let p = AppPaths::from_root(PathBuf::from("/data/user/0/app.dore.mobile/files"));
        assert!(p.config_dir.ends_with("config"));
        assert!(p.data_dir.ends_with("data"));
        assert!(p.cache_dir.ends_with("cache"));
        assert!(p.logs_dir.ends_with("logs"));
    }
}
