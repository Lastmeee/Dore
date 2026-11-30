//! SQLite integrity checks (`PRAGMA quick_check`), corruption quarantine, daily online backups
//! (retaining 7 copies), pre-migration snapshots, and hybrid-library recovery from backup.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, backup::Backup, params};

use crate::error::StorageError;

/// Maximum number of rotating daily backups retained on disk (architecture section 2.5).
pub const MAX_RETAINED_BACKUPS: usize = 7;

/// Minimum interval between automatic daily backups (`24 hours`).
pub const DAILY_BACKUP_INTERVAL_SECS: i64 = 24 * 60 * 60;

/// Key stored in `PROVIDER_STATE` recording the Unix timestamp of the last successful backup.
pub const LAST_BACKUP_AT_KEY: &str = "last_backup_at";

/// Runs `PRAGMA quick_check` on `conn` and returns `true` only if SQLite reports `"ok"`.
pub fn quick_check_ok(conn: &Connection) -> bool {
    let mut stmt = match conn.prepare("PRAGMA quick_check") {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(error = %err, "failed to prepare PRAGMA quick_check");
            return false;
        }
    };
    let rows = match stmt.query_map([], |row| row.get::<_, String>(0)) {
        Ok(r) => r,
        Err(err) => {
            tracing::error!(error = %err, "PRAGMA quick_check execution failed");
            return false;
        }
    };

    let mut saw_ok = false;
    for row in rows {
        match row {
            Ok(line) if line.eq_ignore_ascii_case("ok") => saw_ok = true,
            Ok(problem) => {
                tracing::error!(problem = %problem, "SQLite integrity check reported corruption");
                return false;
            }
            Err(err) => {
                tracing::error!(error = %err, "SQLite integrity check row read error");
                return false;
            }
        }
    }
    saw_ok
}

/// Moves a corrupted database file (and any `-wal`/`-shm` sidecars) into `quarantine_dir`.
pub fn quarantine_database_files(
    db_path: &Path,
    quarantine_dir: &Path,
) -> Result<PathBuf, StorageError> {
    fs::create_dir_all(quarantine_dir)?;
    let stamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let dest = quarantine_dir.join(format!("dore-corrupt-{stamp}.db"));

    if db_path.exists() {
        fs::rename(db_path, &dest)?;
    }

    for suffix in ["-wal", "-shm"] {
        let mut sidecar_os = db_path.as_os_str().to_os_string();
        sidecar_os.push(suffix);
        let sidecar = PathBuf::from(sidecar_os);
        if sidecar.exists() {
            let mut dest_sidecar_os = dest.as_os_str().to_os_string();
            dest_sidecar_os.push(suffix);
            let _ = fs::rename(sidecar, PathBuf::from(dest_sidecar_os));
        }
    }

    tracing::warn!(
        quarantined = %dest.display(),
        "moved corrupted SQLite database to quarantine"
    );
    Ok(dest)
}

/// Creates a consistent online backup of `src_conn` using the SQLite Backup API into `backups_dir`,
/// writes atomically via a temporary file, and prunes old backups beyond `max_keep`.
pub fn create_online_backup(
    src_conn: &Connection,
    backups_dir: &Path,
    prefix: &str,
    max_keep: usize,
) -> Result<PathBuf, StorageError> {
    fs::create_dir_all(backups_dir)?;
    let stamp = Utc::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    let final_path = backups_dir.join(format!("{prefix}-{stamp}.db"));
    let tmp_path = backups_dir.join(format!("{prefix}-{stamp}.db.tmp"));

    {
        let mut dst_conn = Connection::open(&tmp_path)?;
        let backup = Backup::new(src_conn, &mut dst_conn)?;
        backup.run_to_completion(128, Duration::from_millis(5), None)?;
    }

    fs::rename(&tmp_path, &final_path)?;
    prune_old_backups(backups_dir, prefix, max_keep);

    tracing::info!(backup = %final_path.display(), "created SQLite online backup");
    Ok(final_path)
}

/// Checks whether a daily backup is due based on `PROVIDER_STATE.last_backup_at`.
pub fn is_daily_backup_due(conn: &Connection) -> bool {
    let last: Option<String> = conn
        .query_row(
            "SELECT value FROM provider_state WHERE key = ?1",
            params![LAST_BACKUP_AT_KEY],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();

    let Some(raw) = last else {
        return true;
    };
    let Ok(ts) = raw.parse::<i64>() else {
        return true;
    };
    Utc::now().timestamp().saturating_sub(ts) >= DAILY_BACKUP_INTERVAL_SECS
}

/// Records the timestamp of the last completed daily backup in `PROVIDER_STATE`.
pub fn record_last_backup_timestamp(conn: &Connection) -> Result<(), StorageError> {
    let now = Utc::now().timestamp();
    conn.execute(
        "INSERT OR REPLACE INTO provider_state (key, value, updated_at) VALUES (?1, ?2, ?3)",
        params![LAST_BACKUP_AT_KEY, now.to_string(), now],
    )?;
    Ok(())
}

/// Finds the newest valid backup in `backups_dir` and restores local-first user data
/// (hybrid playlists, SoundCloud likes, track catalog, play history, and non-sensitive state)
/// into `fresh_conn`.
pub fn restore_local_data_from_latest_backup(
    fresh_conn: &mut Connection,
    backups_dir: &Path,
) -> Result<Option<PathBuf>, StorageError> {
    if !backups_dir.exists() {
        return Ok(None);
    }

    let mut candidates = list_backup_files(backups_dir, "dore-");
    // Newest first (filenames embed sortable UTC timestamps)
    candidates.sort();
    candidates.reverse();

    for candidate in candidates {
        let backup_conn = match Connection::open_with_flags(&candidate, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(c) => c,
            Err(_) => continue,
        };
        if !quick_check_ok(&backup_conn) {
            continue;
        }

        if let Err(err) = copy_local_data(&backup_conn, fresh_conn) {
            tracing::warn!(
                backup = %candidate.display(),
                error = %err,
                "failed restoring from backup candidate; trying older backup"
            );
            continue;
        }

        tracing::info!(
            backup = %candidate.display(),
            "restored local hybrid playlists and SoundCloud likes from backup"
        );
        return Ok(Some(candidate));
    }

    Ok(None)
}

fn copy_local_data(src: &Connection, dst: &mut Connection) -> Result<(), StorageError> {
    let tx = dst.transaction()?;

    // 1. Restore catalog entries
    {
        let mut sel = src.prepare(
            "SELECT track_uri, provider, native_id, title, artists_json, artists_text, album_json,
                    artwork_url, duration_ms, isrc, explicit, popularity, availability,
                    loudness_lufs, loudness_tp, updated_at
             FROM tracks_catalog",
        )?;
        let mut ins = tx.prepare(
            "INSERT OR REPLACE INTO tracks_catalog (
                track_uri, provider, native_id, title, artists_json, artists_text, album_json,
                artwork_url, duration_ms, isrc, explicit, popularity, availability,
                loudness_lufs, loudness_tp, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        )?;
        let mut fts_ins = tx.prepare(
            "INSERT INTO tracks_fts (track_uri, title, artists_text) VALUES (?1, ?2, ?3)",
        )?;

        let rows = sel.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, Option<i64>>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, Option<f64>>(13)?,
                row.get::<_, Option<f64>>(14)?,
                row.get::<_, i64>(15)?,
            ))
        })?;

        for row in rows {
            let r = row?;
            ins.execute(params![
                r.0, r.1, r.2, r.3, r.4, r.5, r.6, r.7, r.8, r.9, r.10, r.11, r.12, r.13, r.14,
                r.15
            ])?;
            fts_ins.execute(params![r.0, r.3, r.5])?;
        }
    }

    // 2. Restore hybrid playlists (`origin = 'dore_hybrid'`) — cloud playlists will resync from Yandex
    {
        let mut sel = src.prepare(
            "SELECT id, origin, remote_kind, remote_revision, title, description, cover_url, updated_at
             FROM playlists
             WHERE origin = 'dore_hybrid'",
        )?;
        let mut ins = tx.prepare(
            "INSERT OR REPLACE INTO playlists (
                id, origin, remote_kind, remote_revision, title, description, cover_url, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let rows = sel.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })?;
        for row in rows {
            let r = row?;
            ins.execute(params![r.0, r.1, r.2, r.3, r.4, r.5, r.6, r.7])?;
        }
    }

    // 3. Restore playlist items belonging to restored hybrid playlists
    {
        let mut sel = src.prepare(
            "SELECT pi.playlist_id, pi.track_uri, pi.position_order, pi.added_at
             FROM playlist_items pi
             INNER JOIN playlists p ON p.id = pi.playlist_id
             WHERE p.origin = 'dore_hybrid'
             ORDER BY pi.playlist_id, pi.position_order, pi.id",
        )?;
        let mut ins = tx.prepare(
            "INSERT INTO playlist_items (playlist_id, track_uri, position_order, added_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        let rows = sel.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let r = row?;
            ins.execute(params![r.0, r.1, r.2, r.3])?;
        }
    }

    // 4. Restore local SoundCloud likes (Yandex likes resync from cloud)
    {
        let mut sel = src.prepare(
            "SELECT track_uri, provider, liked_at FROM liked_tracks WHERE provider = 'soundcloud'",
        )?;
        let mut ins = tx.prepare(
            "INSERT OR REPLACE INTO liked_tracks (track_uri, provider, liked_at)
             VALUES (?1, ?2, ?3)",
        )?;
        let rows = sel.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let r = row?;
            ins.execute(params![r.0, r.1, r.2])?;
        }
    }

    // 5. Restore recent play history
    {
        let mut sel = src.prepare(
            "SELECT track_uri, played_at, listened_ms
             FROM play_history
             ORDER BY played_at DESC
             LIMIT 500",
        )?;
        let mut ins = tx.prepare(
            "INSERT INTO play_history (track_uri, played_at, listened_ms)
             VALUES (?1, ?2, ?3)",
        )?;
        let rows = sel.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let r = row?;
            ins.execute(params![r.0, r.1, r.2])?;
        }
    }

    tx.commit()?;
    Ok(())
}

fn list_backup_files(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(prefix) && name.ends_with(".db"))
        })
        .collect()
}

fn prune_old_backups(backups_dir: &Path, prefix: &str, max_keep: usize) {
    let mut files = list_backup_files(backups_dir, prefix);
    if files.len() <= max_keep {
        return;
    }
    files.sort();
    let to_remove = files.len().saturating_sub(max_keep);
    for old_path in files.into_iter().take(to_remove) {
        if let Err(err) = fs::remove_file(&old_path) {
            tracing::warn!(
                path = %old_path.display(),
                error = %err,
                "failed removing expired SQLite backup"
            );
        }
    }
}
