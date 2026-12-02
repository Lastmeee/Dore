//! Asynchronous `Storage` facade backed by a single dedicated SQLite writer OS thread
//! and a bounded pool of concurrent read-only WAL connections (architecture section 13).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};

use dore_domain::{
    Loudness, Playlist, PlaylistSummary, RemotePlaylistFull, RemotePlaylistSummary, TrackUri,
    UnifiedTrack,
};
use rusqlite::{Connection, OpenFlags};
use tokio::sync::{Semaphore, oneshot};

use crate::error::{StorageError, StorageOpenReport};
use crate::maintenance::{
    MAX_RETAINED_BACKUPS, create_online_backup, is_daily_backup_due, quarantine_database_files,
    quick_check_ok, record_last_backup_timestamp, restore_local_data_from_latest_backup,
};
use crate::migrations::{
    LATEST_SCHEMA_VERSION, apply_migrations, configure_ro_connection, configure_rw_connection,
    current_schema_version,
};
use crate::outbox::{OutboxEntry, OutboxStatus};
use crate::repo;

/// Configuration for opening a persistent on-disk [`Storage`] database.
#[derive(Debug, Clone)]
pub struct StorageConfig {
    /// Path to the primary SQLite database file (e.g. `%APPDATA%\dore\dore.db`).
    pub db_path: PathBuf,
    /// Directory storing rotating daily and pre-migration backups (max 7 kept).
    pub backups_dir: PathBuf,
    /// Directory where corrupted databases are quarantined if `PRAGMA quick_check` fails.
    pub quarantine_dir: PathBuf,
    /// Number of read-only connections in the WAL read pool (default `4`).
    pub read_pool_size: usize,
    /// Whether to run automatic daily backup check on startup (default `true`).
    pub auto_daily_backup: bool,
}

impl StorageConfig {
    /// Builds a [`StorageConfig`] rooted inside `data_dir`.
    #[must_use]
    pub fn in_data_dir(data_dir: impl AsRef<Path>) -> Self {
        let base = data_dir.as_ref();
        Self {
            db_path: base.join("dore.db"),
            backups_dir: base.join("backups"),
            quarantine_dir: base.join("quarantine"),
            read_pool_size: 4,
            auto_daily_backup: true,
        }
    }
}

type WriteJob = Box<dyn FnOnce(&mut Connection) + Send + 'static>;

struct ReadPool {
    semaphore: Arc<Semaphore>,
    conns: Arc<Mutex<Vec<Connection>>>,
}

impl ReadPool {
    fn new(db_path: &Path, size: usize) -> Result<Self, StorageError> {
        let count = size.max(1);
        let mut conns = Vec::with_capacity(count);
        for _ in 0..count {
            let conn = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            configure_ro_connection(&conn)?;
            conns.push(conn);
        }
        Ok(Self {
            semaphore: Arc::new(Semaphore::new(count)),
            conns: Arc::new(Mutex::new(conns)),
        })
    }

    async fn read<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| StorageError::WriterClosed)?;

        let conns = Arc::clone(&self.conns);
        tokio::task::spawn_blocking(move || {
            let conn = {
                let mut guard = conns
                    .lock()
                    .map_err(|_| StorageError::Sqlite("read pool mutex poisoned".to_owned()))?;
                guard.pop()
            }
            .ok_or_else(|| StorageError::Sqlite("read pool exhausted".to_owned()))?;

            let result = f(&conn);

            if let Ok(mut guard) = conns.lock() {
                guard.push(conn);
            }
            result
        })
        .await
        .map_err(|err| StorageError::Sqlite(format!("read task join error: {err}")))?
    }
}

struct StorageInner {
    writer_tx: Mutex<Option<mpsc::Sender<WriteJob>>>,
    writer_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    read_pool: Option<ReadPool>,
    backups_dir: Option<PathBuf>,
    open_report: StorageOpenReport,
}

impl Drop for StorageInner {
    fn drop(&mut self) {
        // Drop the sender first so the writer thread exits its recv loop and closes SQLite cleanly.
        if let Ok(mut tx) = self.writer_tx.lock() {
            let _ = tx.take();
        }
        // Drop read pool connections before joining writer so WAL checkpoint can complete cleanly.
        let _ = self.read_pool.take();
        if let Ok(mut handle) = self.writer_handle.lock()
            && let Some(jh) = handle.take()
        {
            let _ = jh.join();
        }
    }
}

/// Thread-safe, cheaply cloneable handle to Dore's local SQLite persistence engine.
#[derive(Clone)]
pub struct Storage {
    inner: Arc<StorageInner>,
}

impl Storage {
    /// Opens (or initializes) a persistent WAL SQLite database with startup integrity check,
    /// automatic corruption quarantine + backup restore, pre-migration backup, stuck `in_flight`
    /// outbox recovery, and daily online backup.
    pub fn open(config: StorageConfig) -> Result<Self, StorageError> {
        if let Some(parent) = config.db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::create_dir_all(&config.backups_dir)?;
        fs::create_dir_all(&config.quarantine_dir)?;

        let mut report = StorageOpenReport::default();
        let existed = config.db_path.exists();

        let mut rw_conn = match open_and_verify_rw(&config.db_path) {
            Ok(conn) => conn,
            Err(err) => {
                tracing::error!(
                    db = %config.db_path.display(),
                    error = %err,
                    "SQLite database failed integrity verification on startup; quarantining"
                );
                let quarantined =
                    quarantine_database_files(&config.db_path, &config.quarantine_dir)?;
                report.recovered_from_corruption = true;
                report.quarantined_path = Some(quarantined);

                let mut fresh = Connection::open(&config.db_path)?;
                configure_rw_connection(&fresh)?;
                apply_migrations(&mut fresh)?;
                report.restored_from_backup =
                    restore_local_data_from_latest_backup(&mut fresh, &config.backups_dir)?;
                fresh
            }
        };

        // Pre-migration backup when upgrading an existing valid database
        let cur_ver = current_schema_version(&rw_conn)?;
        if existed && !report.recovered_from_corruption && cur_ver > 0 && cur_ver < LATEST_SCHEMA_VERSION {
            let _ = create_online_backup(
                &rw_conn,
                &config.backups_dir,
                "dore-premigrate",
                MAX_RETAINED_BACKUPS,
            );
        }

        apply_migrations(&mut rw_conn)?;
        report.reset_in_flight_outbox = repo::reset_in_flight_to_pending(&rw_conn)?;

        if config.auto_daily_backup && is_daily_backup_due(&rw_conn) {
            match create_online_backup(
                &rw_conn,
                &config.backups_dir,
                "dore-backup",
                MAX_RETAINED_BACKUPS,
            ) {
                Ok(path) => {
                    let _ = record_last_backup_timestamp(&rw_conn);
                    report.created_backup = Some(path);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "startup daily SQLite backup failed");
                }
            }
        }

        let read_pool = ReadPool::new(&config.db_path, config.read_pool_size)?;
        let (writer_tx, writer_handle) = spawn_writer_thread(rw_conn)?;

        Ok(Self {
            inner: Arc::new(StorageInner {
                writer_tx: Mutex::new(Some(writer_tx)),
                writer_handle: Mutex::new(Some(writer_handle)),
                read_pool: Some(read_pool),
                backups_dir: Some(config.backups_dir),
                open_report: report,
            }),
        })
    }

    /// Opens an isolated in-memory SQLite database (for fast unit tests in `dore-core` and `dore-storage`).
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        apply_migrations(&mut conn)?;
        let (writer_tx, writer_handle) = spawn_writer_thread(conn)?;

        Ok(Self {
            inner: Arc::new(StorageInner {
                writer_tx: Mutex::new(Some(writer_tx)),
                writer_handle: Mutex::new(Some(writer_handle)),
                read_pool: None,
                backups_dir: None,
                open_report: StorageOpenReport::default(),
            }),
        })
    }

    /// Returns diagnostics from opening this database (quarantine, backup restore, outbox recovery).
    #[must_use]
    pub fn open_report(&self) -> &StorageOpenReport {
        &self.inner.open_report
    }

    /// Runs a write closure exclusively on the dedicated writer OS thread.
    pub async fn write<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&mut Connection) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        let job: WriteJob = Box::new(move |conn| {
            let res = f(conn);
            let _ = reply_tx.send(res);
        });
        let tx = {
            let guard = self
                .inner
                .writer_tx
                .lock()
                .map_err(|_| StorageError::WriterClosed)?;
            guard.clone().ok_or(StorageError::WriterClosed)?
        };
        tx.send(job).map_err(|_| StorageError::WriterClosed)?;
        reply_rx.await.map_err(|_| StorageError::WriterClosed)?
    }

    /// Runs a read-only closure on the WAL read pool (or the writer thread for `:memory:` DBs).
    pub async fn read<F, T>(&self, f: F) -> Result<T, StorageError>
    where
        F: FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
        T: Send + 'static,
    {
        if let Some(pool) = &self.inner.read_pool {
            pool.read(f).await
        } else {
            self.write(move |conn| f(conn)).await
        }
    }

    /// Triggers an on-demand online backup if backed by a file database.
    pub async fn run_backup_now(&self) -> Result<Option<PathBuf>, StorageError> {
        let Some(backups_dir) = self.inner.backups_dir.clone() else {
            return Ok(None);
        };
        self.write(move |conn| {
            let path =
                create_online_backup(conn, &backups_dir, "dore-backup", MAX_RETAINED_BACKUPS)?;
            record_last_backup_timestamp(conn)?;
            Ok(Some(path))
        })
        .await
    }

    /// Checks if a daily backup is due and creates one if so.
    pub async fn maybe_run_daily_backup(&self) -> Result<Option<PathBuf>, StorageError> {
        let Some(backups_dir) = self.inner.backups_dir.clone() else {
            return Ok(None);
        };
        self.write(move |conn| {
            if !is_daily_backup_due(conn) {
                return Ok(None);
            }
            let path =
                create_online_backup(conn, &backups_dir, "dore-backup", MAX_RETAINED_BACKUPS)?;
            record_last_backup_timestamp(conn)?;
            Ok(Some(path))
        })
        .await
    }

    // --- High-level async repository methods ---

    /// Upserts a batch of tracks into `tracks_catalog` and `tracks_fts`.
    pub async fn upsert_tracks(&self, tracks: Vec<UnifiedTrack>) -> Result<(), StorageError> {
        self.write(move |conn| repo::upsert_tracks(conn, &tracks))
            .await
    }

    /// Retrieves a track by canonical URI.
    pub async fn get_track(&self, uri: TrackUri) -> Result<Option<UnifiedTrack>, StorageError> {
        self.read(move |conn| repo::get_track(conn, &uri)).await
    }

    /// Persists measured integrated loudness for `uri` (e.g. SoundCloud track after playback).
    pub async fn update_track_loudness(
        &self,
        uri: TrackUri,
        loudness: Loudness,
    ) -> Result<(), StorageError> {
        self.write(move |conn| repo::update_track_loudness(conn, &uri, loudness))
            .await
    }

    /// Full-text searches the local catalog via SQLite FTS5.
    pub async fn search_local_fts(
        &self,
        query: String,
        limit: usize,
    ) -> Result<Vec<UnifiedTrack>, StorageError> {
        self.read(move |conn| repo::search_local_fts(conn, &query, limit))
            .await
    }

    /// Lists all liked tracks (Yandex + SoundCloud), newest first.
    pub async fn list_liked_tracks(&self) -> Result<Vec<UnifiedTrack>, StorageError> {
        self.read(repo::list_liked_tracks).await
    }

    /// Returns the set of liked `TrackUri`s.
    pub async fn liked_uri_set(&self) -> Result<HashSet<TrackUri>, StorageError> {
        self.read(repo::liked_uri_set).await
    }

    /// Optimistically toggles ❤️ for `track` and coalesces the Yandex outbox mutation atomically.
    pub async fn toggle_like_optimistic(&self, track: UnifiedTrack) -> Result<bool, StorageError> {
        self.write(move |conn| repo::toggle_like_optimistic(conn, &track))
            .await
    }

    /// Applies a fresh Yandex server likes snapshot while overlaying unsent local outbox mutations.
    pub async fn apply_yandex_likes_snapshot(
        &self,
        server_tracks: Vec<(UnifiedTrack, i64)>,
        server_revision: u64,
    ) -> Result<(), StorageError> {
        self.write(move |conn| {
            repo::apply_yandex_likes_snapshot(conn, &server_tracks, server_revision)
        })
        .await
    }

    /// Lists all local hybrid and cached Yandex cloud playlists.
    pub async fn list_playlist_summaries(&self) -> Result<Vec<PlaylistSummary>, StorageError> {
        self.read(repo::list_playlist_summaries).await
    }

    /// Loads a full playlist with ordered tracks.
    pub async fn get_playlist(&self, playlist_id: String) -> Result<Option<Playlist>, StorageError> {
        self.read(move |conn| repo::get_playlist(conn, &playlist_id))
            .await
    }

    /// Creates a new local hybrid Dore playlist.
    pub async fn create_hybrid_playlist(
        &self,
        title: String,
        description: Option<String>,
    ) -> Result<PlaylistSummary, StorageError> {
        self.write(move |conn| repo::create_hybrid_playlist(conn, &title, description.as_deref()))
            .await
    }

    /// Updates a playlist's cover artwork URL.
    pub async fn update_playlist_cover(
        &self,
        playlist_id: String,
        cover_url: Option<String>,
    ) -> Result<(), StorageError> {
        self.write(move |conn| repo::update_playlist_cover(conn, &playlist_id, cover_url.as_deref()))
            .await
    }

    /// Deletes a local hybrid Dore playlist.
    pub async fn delete_hybrid_playlist(&self, playlist_id: String) -> Result<bool, StorageError> {
        self.write(move |conn| repo::delete_hybrid_playlist(conn, &playlist_id))
            .await
    }

    /// Copies a cloud playlist into a new editable hybrid Dore playlist.
    pub async fn clone_cloud_to_hybrid(
        &self,
        source_playlist_id: String,
    ) -> Result<Playlist, StorageError> {
        self.write(move |conn| repo::clone_cloud_to_hybrid(conn, &source_playlist_id))
            .await
    }

    /// Adds `track` to `playlist_id` (hybrid immediately, cloud optimistically + outbox).
    pub async fn add_track_to_playlist(
        &self,
        playlist_id: String,
        track: UnifiedTrack,
    ) -> Result<Playlist, StorageError> {
        self.write(move |conn| repo::add_track_to_playlist(conn, &playlist_id, &track))
            .await
    }

    /// Removes track at `index` from `playlist_id` (hybrid immediately, cloud optimistically + outbox).
    pub async fn remove_track_from_playlist(
        &self,
        playlist_id: String,
        index: usize,
    ) -> Result<Playlist, StorageError> {
        self.write(move |conn| repo::remove_track_from_playlist(conn, &playlist_id, index))
            .await
    }

    /// Reorders a track inside a hybrid playlist using fractional ordering.
    pub async fn reorder_hybrid_playlist_track(
        &self,
        playlist_id: String,
        from: usize,
        to: usize,
    ) -> Result<Playlist, StorageError> {
        self.write(move |conn| repo::reorder_hybrid_playlist_track(conn, &playlist_id, from, to))
            .await
    }

    /// Replaces all tracks in a hybrid playlist (used for stress playlist generation).
    pub async fn replace_hybrid_playlist_tracks(
        &self,
        playlist_id: String,
        tracks: Vec<UnifiedTrack>,
    ) -> Result<Playlist, StorageError> {
        self.write(move |conn| repo::replace_hybrid_playlist_tracks(conn, &playlist_id, &tracks))
            .await
    }

    /// Syncs Yandex cloud playlist summaries and returns `remote_kind`s needing full track fetch.
    pub async fn sync_yandex_playlist_summaries(
        &self,
        summaries: Vec<RemotePlaylistSummary>,
    ) -> Result<Vec<String>, StorageError> {
        self.write(move |conn| repo::sync_yandex_playlist_summaries(conn, &summaries))
            .await
    }

    /// Replaces a cached Yandex cloud playlist's tracks and overlays pending outbox ops.
    pub async fn upsert_yandex_playlist_full(
        &self,
        remote: RemotePlaylistFull,
    ) -> Result<(), StorageError> {
        self.write(move |conn| repo::upsert_yandex_playlist_full(conn, &remote))
            .await
    }

    /// Updates a cloud playlist's confirmed server revision.
    pub async fn update_playlist_revision(
        &self,
        playlist_id: String,
        new_revision: u64,
    ) -> Result<(), StorageError> {
        self.write(move |conn| repo::update_playlist_revision(conn, &playlist_id, new_revision))
            .await
    }

    /// Records a track play into `play_history`.
    pub async fn record_play(
        &self,
        track: UnifiedTrack,
        listened_ms: u64,
    ) -> Result<(), StorageError> {
        self.write(move |conn| repo::record_play(conn, &track, listened_ms))
            .await
    }

    /// Returns up to `limit` distinct recently played tracks.
    pub async fn recent_tracks(&self, limit: usize) -> Result<Vec<UnifiedTrack>, StorageError> {
        self.read(move |conn| repo::recent_tracks(conn, limit))
            .await
    }

    /// Claims up to `limit` due outbox entries respecting per-key FIFO ordering.
    pub async fn claim_due_outbox_entries(
        &self,
        now_ts: i64,
        limit: usize,
    ) -> Result<Vec<OutboxEntry>, StorageError> {
        self.write(move |conn| repo::claim_due_outbox_entries(conn, now_ts, limit))
            .await
    }

    /// Deletes completed outbox entries.
    pub async fn mark_outbox_completed(&self, ids: Vec<i64>) -> Result<(), StorageError> {
        self.write(move |conn| repo::mark_outbox_completed(conn, &ids))
            .await
    }

    /// Schedules an exponential retry or transitions to `failed` after `MAX_OUTBOX_RETRIES`.
    pub async fn mark_outbox_retry(
        &self,
        id: i64,
        error_msg: String,
        now_ts: i64,
    ) -> Result<OutboxStatus, StorageError> {
        self.write(move |conn| repo::mark_outbox_retry(conn, id, &error_msg, now_ts))
            .await
    }

    /// Marks an outbox entry permanently `failed`.
    pub async fn mark_outbox_failed(
        &self,
        id: i64,
        error_msg: String,
    ) -> Result<(), StorageError> {
        self.write(move |conn| repo::mark_outbox_failed(conn, id, &error_msg))
            .await
    }

    /// Releases claimed outbox entries back to `pending` without incrementing retry count (e.g. `401`).
    pub async fn release_outbox_to_pending(
        &self,
        ids: Vec<i64>,
        next_attempt_at: i64,
        last_error: Option<String>,
    ) -> Result<(), StorageError> {
        self.write(move |conn| {
            repo::release_outbox_to_pending(conn, &ids, next_attempt_at, last_error.as_deref())
        })
        .await
    }

    /// Counts pending/in-flight outbox entries.
    pub async fn outbox_pending_count(&self) -> Result<usize, StorageError> {
        self.read(repo::outbox_pending_count).await
    }

    /// Lists failed outbox entries.
    pub async fn list_failed_outbox(&self) -> Result<Vec<OutboxEntry>, StorageError> {
        self.read(repo::list_failed_outbox).await
    }

    /// Reads a key from `provider_state`.
    pub async fn get_provider_state(&self, key: String) -> Result<Option<String>, StorageError> {
        self.read(move |conn| repo::get_provider_state(conn, &key))
            .await
    }

    /// Writes a key-value entry to `provider_state`.
    pub async fn set_provider_state(&self, key: String, value: String) -> Result<(), StorageError> {
        self.write(move |conn| repo::set_provider_state(conn, &key, &value))
            .await
    }

    /// Deletes a key from `provider_state`.
    pub async fn delete_provider_state(&self, key: String) -> Result<(), StorageError> {
        self.write(move |conn| repo::delete_provider_state(conn, &key))
            .await
    }

    /// Clears Yandex cloud-cached data on logout while keeping hybrid playlists & SoundCloud likes.
    pub async fn clear_yandex_cloud_data(&self) -> Result<(), StorageError> {
        self.write(repo::clear_yandex_cloud_data).await
    }

    /// Inserts or updates an imported local audio track.
    pub async fn upsert_local_track(
        &self,
        record: repo::LocalTrackRecord,
    ) -> Result<(), StorageError> {
        self.write(move |conn| repo::upsert_local_track(conn, &record))
            .await
    }

    /// Lists all imported local tracks.
    pub async fn list_local_tracks(&self) -> Result<Vec<UnifiedTrack>, StorageError> {
        self.read(repo::list_local_tracks).await
    }

    /// Returns `(file_path, codec_label)` for a local track URI.
    pub async fn get_local_track_path(
        &self,
        track_uri: TrackUri,
    ) -> Result<Option<(std::path::PathBuf, String)>, StorageError> {
        self.read(move |conn| repo::get_local_track_path(conn, &track_uri))
            .await
    }

    /// Removes a local track from the library.
    pub async fn remove_local_track(&self, track_uri: TrackUri) -> Result<bool, StorageError> {
        self.write(move |conn| repo::remove_local_track(conn, &track_uri))
            .await
    }

    /// Inserts or updates an offline download record.
    pub async fn upsert_offline_download(
        &self,
        track: UnifiedTrack,
        record: repo::OfflineDownloadRecord,
    ) -> Result<(), StorageError> {
        self.write(move |conn| repo::upsert_offline_download(conn, &track, &record))
            .await
    }

    /// Fetches an offline download record by `track_uri`.
    pub async fn get_offline_download(
        &self,
        track_uri: TrackUri,
    ) -> Result<Option<repo::OfflineDownloadRecord>, StorageError> {
        self.read(move |conn| repo::get_offline_download(conn, &track_uri))
            .await
    }

    /// Lists all offline-downloaded tracks.
    pub async fn list_offline_tracks(&self) -> Result<Vec<UnifiedTrack>, StorageError> {
        self.read(repo::list_offline_tracks).await
    }

    /// Deletes an offline download record and returns its file path if present.
    pub async fn delete_offline_download(
        &self,
        track_uri: TrackUri,
    ) -> Result<Option<std::path::PathBuf>, StorageError> {
        self.write(move |conn| repo::delete_offline_download(conn, &track_uri))
            .await
    }

    /// Clears all offline download records and returns their file paths.
    pub async fn clear_all_offline_downloads(
        &self,
    ) -> Result<Vec<std::path::PathBuf>, StorageError> {
        self.write(|conn| repo::clear_all_offline_downloads(conn)).await
    }

    /// Returns total bytes used by offline downloads.
    pub async fn offline_storage_total_bytes(&self) -> Result<u64, StorageError> {
        self.read(repo::offline_storage_total_bytes).await
    }
}

fn open_and_verify_rw(db_path: &Path) -> Result<Connection, StorageError> {
    let conn = Connection::open(db_path)?;
    configure_rw_connection(&conn)?;
    if !quick_check_ok(&conn) {
        return Err(StorageError::Sqlite(
            "PRAGMA quick_check обнаружил повреждение БД".to_owned(),
        ));
    }
    Ok(conn)
}

fn spawn_writer_thread(
    mut conn: Connection,
) -> Result<(mpsc::Sender<WriteJob>, std::thread::JoinHandle<()>), StorageError> {
    let (tx, rx) = mpsc::channel::<WriteJob>();
    let handle = std::thread::Builder::new()
        .name("dore-db-writer".to_owned())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                job(&mut conn);
            }
            tracing::debug!("dore-db-writer thread exiting cleanly");
        })
        .map_err(|err| StorageError::Io(format!("не удалось запустить поток записи БД: {err}")))?;
    Ok((tx, handle))
}
