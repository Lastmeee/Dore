//! Typed errors and startup diagnostics for `dore-storage`.

use std::path::PathBuf;

/// Errors returned by SQLite storage operations.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    /// Underlying SQLite failure.
    #[error("ошибка базы данных SQLite: {0}")]
    Sqlite(String),

    /// Filesystem I/O failure during directory creation, backup, or quarantine.
    #[error("ошибка файловой системы хранилища: {0}")]
    Io(String),

    /// JSON serialization or deserialization failure for stored columns.
    #[error("ошибка формата данных в БД: {0}")]
    Serialization(String),

    /// Requested entity was not found in the local database.
    #[error("запись не найдена: {0}")]
    NotFound(String),

    /// Invalid state or argument supplied to a repository operation.
    #[error("некорректная операция хранилища: {0}")]
    InvalidInput(String),

    /// Dedicated DB writer thread is no longer running.
    #[error("поток записи базы данных остановлен")]
    WriterClosed,
}

impl From<rusqlite::Error> for StorageError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value.to_string())
    }
}

impl From<std::io::Error> for StorageError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(value: serde_json::Error) -> Self {
        Self::Serialization(value.to_string())
    }
}

/// Summary produced when opening the local SQLite database at startup.
#[derive(Debug, Clone, Default)]
pub struct StorageOpenReport {
    /// Whether corruption was detected by `PRAGMA quick_check` (or open error) and quarantined.
    pub recovered_from_corruption: bool,
    /// Path where the corrupted database was moved, if any.
    pub quarantined_path: Option<PathBuf>,
    /// Whether hybrid playlists / local SoundCloud likes were restored from a backup after quarantine.
    pub restored_from_backup: Option<PathBuf>,
    /// Number of stuck `in_flight` outbox rows reset back to `pending` on startup.
    pub reset_in_flight_outbox: usize,
    /// Path to a newly created daily backup, if a backup ran during startup.
    pub created_backup: Option<PathBuf>,
}
