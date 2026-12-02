//! Versioned SQLite schema migrations (`SCHEMA_META`) and FTS5 catalog indexing.
//!
//! Matches architecture section 13 (`TRACKS_CATALOG`, `TRACKS_FTS`, `PLAYLISTS`,
//! `PLAYLIST_ITEMS`, `LIKED_TRACKS`, `SYNC_OUTBOX`, `PLAY_HISTORY`, `PROVIDER_STATE`, `SCHEMA_META`).

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::StorageError;

/// Latest SQLite schema version supported by this build.
pub const LATEST_SCHEMA_VERSION: i64 = 3;

struct Migration {
    version: i64,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    sql: r#"
CREATE TABLE IF NOT EXISTS schema_meta (
    version INTEGER PRIMARY KEY,
    applied_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tracks_catalog (
    track_uri TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    native_id TEXT NOT NULL,
    title TEXT NOT NULL,
    artists_json TEXT NOT NULL,
    artists_text TEXT NOT NULL DEFAULT '',
    album_json TEXT,
    artwork_url TEXT,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    isrc TEXT,
    explicit INTEGER NOT NULL DEFAULT 0,
    popularity INTEGER,
    availability TEXT NOT NULL DEFAULT 'ok',
    loudness_lufs REAL,
    loudness_tp REAL,
    updated_at INTEGER NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS tracks_fts USING fts5(
    track_uri UNINDEXED,
    title,
    artists_text,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TABLE IF NOT EXISTS playlists (
    id TEXT PRIMARY KEY,
    origin TEXT NOT NULL,
    remote_kind TEXT,
    remote_revision INTEGER,
    title TEXT NOT NULL,
    description TEXT,
    cover_url TEXT,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS playlist_items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    track_uri TEXT NOT NULL REFERENCES tracks_catalog(track_uri),
    position_order REAL NOT NULL,
    added_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_playlist_items_order
    ON playlist_items(playlist_id, position_order, id);

CREATE TABLE IF NOT EXISTS liked_tracks (
    track_uri TEXT PRIMARY KEY REFERENCES tracks_catalog(track_uri),
    provider TEXT NOT NULL,
    liked_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_liked_tracks_order
    ON liked_tracks(liked_at DESC, track_uri);

CREATE TABLE IF NOT EXISTS sync_outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    action_type TEXT NOT NULL,
    coalesce_key TEXT NOT NULL,
    target_playlist_id TEXT,
    base_revision INTEGER,
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    retry_count INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sync_outbox_due
    ON sync_outbox(status, next_attempt_at, id);

CREATE INDEX IF NOT EXISTS idx_sync_outbox_key
    ON sync_outbox(coalesce_key, id);

CREATE TABLE IF NOT EXISTS play_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    track_uri TEXT NOT NULL REFERENCES tracks_catalog(track_uri),
    played_at INTEGER NOT NULL,
    listened_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_play_history_recent
    ON play_history(played_at DESC, id DESC);

CREATE TABLE IF NOT EXISTS provider_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
"#,
},
Migration {
    version: 2,
    sql: r#"
CREATE TABLE IF NOT EXISTS local_tracks (
    track_uri TEXT PRIMARY KEY REFERENCES tracks_catalog(track_uri) ON DELETE CASCADE,
    file_path TEXT NOT NULL UNIQUE,
    file_size_bytes INTEGER NOT NULL DEFAULT 0,
    codec_label TEXT NOT NULL DEFAULT '',
    added_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_local_tracks_added
    ON local_tracks(added_at DESC, track_uri);
"#,
},
Migration {
    version: 3,
    sql: r#"
CREATE TABLE IF NOT EXISTS offline_downloads (
    track_uri TEXT PRIMARY KEY REFERENCES tracks_catalog(track_uri) ON DELETE CASCADE,
    file_path TEXT NOT NULL,
    file_size_bytes INTEGER NOT NULL DEFAULT 0,
    codec TEXT NOT NULL DEFAULT '',
    container TEXT NOT NULL DEFAULT '',
    bitrate_kbps INTEGER,
    quality TEXT NOT NULL DEFAULT 'lossless',
    downloaded_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_offline_downloads_at
    ON offline_downloads(downloaded_at DESC, track_uri);
"#,
}];

/// Configures standard reliability PRAGMAs on a read-write SQLite connection.
pub fn configure_rw_connection(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

/// Configures PRAGMAs on a read-only SQLite connection in the read pool.
pub fn configure_ro_connection(conn: &Connection) -> Result<(), StorageError> {
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

/// Returns the current applied schema version (or `0` for an empty/uninitialized database).
pub fn current_schema_version(conn: &Connection) -> Result<i64, StorageError> {
    let has_meta: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'schema_meta'",
            [],
            |row| row.get(0),
        )
        .optional()?;

    if has_meta.is_none() {
        return Ok(0);
    }

    let max_ver: Option<i64> = conn
        .query_row("SELECT MAX(version) FROM schema_meta", [], |row| row.get(0))
        .optional()?
        .flatten();
    Ok(max_ver.unwrap_or(0))
}

/// Applies all pending migrations transactionally, updating `schema_meta`.
///
/// Returns the number of newly applied migrations.
pub fn apply_migrations(conn: &mut Connection) -> Result<usize, StorageError> {
    let current = current_schema_version(conn)?;
    let mut applied = 0usize;

    for migration in MIGRATIONS {
        if migration.version <= current {
            continue;
        }

        let tx = conn.transaction()?;
        tx.execute_batch(migration.sql)?;
        let now = Utc::now().timestamp();
        tx.execute(
            "INSERT OR REPLACE INTO schema_meta (version, applied_at) VALUES (?1, ?2)",
            params![migration.version, now],
        )?;
        tx.commit()?;
        applied = applied.saturating_add(1);
        tracing::info!(version = migration.version, "applied SQLite schema migration");
    }

    Ok(applied)
}
