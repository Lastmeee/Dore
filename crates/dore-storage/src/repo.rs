//! Synchronous SQLite repository functions invoked on the writer thread (writes)
//! or read-pool connections (reads).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, TimeZone, Utc};
use dore_domain::{
    Album, Artist, Loudness, Playlist, PlaylistItem, PlaylistOrigin, PlaylistSummary,
    PlaylistTrackRef, ProviderKind, RemotePlaylistFull, RemotePlaylistSummary, TrackAvailability,
    TrackUri, UnavailableReason, UnifiedTrack,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use uuid::Uuid;

use crate::error::StorageError;
use crate::fractional::{order_between, order_for_move, rebalance_orders};
use crate::outbox::{
    LikeCoalesceDecision, MAX_OUTBOX_RETRIES, OutboxActionType, OutboxEntry, OutboxPayload,
    OutboxStatus, decide_like_coalesce, outbox_backoff_secs,
};

fn ts_to_utc(ts: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(ts, 0).single().unwrap_or_else(Utc::now)
}

fn provider_slug(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Yandex => "yandex",
        ProviderKind::SoundCloud => "soundcloud",
        ProviderKind::Local => "local",
    }
}

fn parse_availability(slug: &str) -> TrackAvailability {
    match slug {
        "ok" => TrackAvailability::Available,
        "region" => TrackAvailability::Unavailable(UnavailableReason::Region),
        "subscription" => TrackAvailability::Unavailable(UnavailableReason::SubscriptionRequired),
        "drm" => TrackAvailability::Unavailable(UnavailableReason::DrmProtected),
        "preview" => TrackAvailability::Unavailable(UnavailableReason::PreviewOnly),
        "removed" => TrackAvailability::Unavailable(UnavailableReason::Removed),
        _ => TrackAvailability::Available,
    }
}

fn parse_origin(slug: &str) -> PlaylistOrigin {
    match slug {
        "yandex_cloud" => PlaylistOrigin::YandexCloud,
        _ => PlaylistOrigin::DoreHybrid,
    }
}

fn origin_slug(origin: PlaylistOrigin) -> &'static str {
    match origin {
        PlaylistOrigin::DoreHybrid => "dore_hybrid",
        PlaylistOrigin::YandexCloud => "yandex_cloud",
    }
}

fn row_to_track(row: &Row<'_>, col_offset: usize) -> rusqlite::Result<UnifiedTrack> {
    let uri_str: String = row.get(col_offset)?;
    let title: String = row.get(col_offset + 1)?;
    let artists_json: String = row.get(col_offset + 2)?;
    let album_json: Option<String> = row.get(col_offset + 3)?;
    let artwork_url: Option<String> = row.get(col_offset + 4)?;
    let duration_ms: i64 = row.get(col_offset + 5)?;
    let isrc: Option<String> = row.get(col_offset + 6)?;
    let explicit_int: i64 = row.get(col_offset + 7)?;
    let popularity_opt: Option<i64> = row.get(col_offset + 8)?;
    let availability_slug: String = row.get(col_offset + 9)?;
    let lufs_opt: Option<f64> = row.get(col_offset + 10)?;
    let tp_opt: Option<f64> = row.get(col_offset + 11)?;

    let uri = uri_str.parse::<TrackUri>().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            col_offset,
            rusqlite::types::Type::Text,
            Box::new(err),
        )
    })?;
    let artists: Vec<Artist> = serde_json::from_str(&artists_json).unwrap_or_default();
    let album: Option<Album> = album_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Album>(raw).ok());
    let loudness = lufs_opt.map(|i| Loudness {
        integrated_lufs: i as f32,
        true_peak_db: tp_opt.map(|tp| tp as f32),
    });

    Ok(UnifiedTrack {
        uri,
        title,
        artists,
        album,
        duration_ms: u64::try_from(duration_ms.max(0)).unwrap_or(0),
        artwork_url,
        isrc,
        explicit: explicit_int != 0,
        popularity: popularity_opt.and_then(|v| u64::try_from(v).ok()),
        availability: parse_availability(&availability_slug),
        loudness,
    })
}

const TRACK_SELECT_COLS: &str = "tc.track_uri, tc.title, tc.artists_json, tc.album_json, \
    tc.artwork_url, tc.duration_ms, tc.isrc, tc.explicit, tc.popularity, tc.availability, \
    tc.loudness_lufs, tc.loudness_tp";

// ============================================================================
// Catalog + FTS5
// ============================================================================

/// Upserts a single track into `tracks_catalog` and refreshes its `tracks_fts` entry.
/// Preserves an existing measured `loudness_lufs` when the incoming track has `loudness = None`.
pub fn upsert_track_tx(tx: &Transaction<'_>, track: &UnifiedTrack) -> Result<(), StorageError> {
    let uri_str = track.uri.to_string();
    let provider = provider_slug(track.provider());
    let artists_json = serde_json::to_string(&track.artists)?;
    let artists_text = track.artists_display();
    let album_json = track
        .album
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let duration_ms = i64::try_from(track.duration_ms).unwrap_or(i64::MAX);
    let popularity = track
        .popularity
        .map(|p| i64::try_from(p).unwrap_or(i64::MAX));
    let lufs = track.loudness.map(|l| f64::from(l.integrated_lufs));
    let tp = track
        .loudness
        .and_then(|l| l.true_peak_db)
        .map(f64::from);
    let now = Utc::now().timestamp();

    tx.execute(
        "INSERT INTO tracks_catalog (
            track_uri, provider, native_id, title, artists_json, artists_text, album_json,
            artwork_url, duration_ms, isrc, explicit, popularity, availability,
            loudness_lufs, loudness_tp, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
        ON CONFLICT(track_uri) DO UPDATE SET
            title = excluded.title,
            artists_json = excluded.artists_json,
            artists_text = excluded.artists_text,
            album_json = COALESCE(excluded.album_json, tracks_catalog.album_json),
            artwork_url = COALESCE(excluded.artwork_url, tracks_catalog.artwork_url),
            duration_ms = CASE WHEN excluded.duration_ms > 0 THEN excluded.duration_ms ELSE tracks_catalog.duration_ms END,
            isrc = COALESCE(excluded.isrc, tracks_catalog.isrc),
            explicit = excluded.explicit,
            popularity = COALESCE(excluded.popularity, tracks_catalog.popularity),
            availability = excluded.availability,
            loudness_lufs = COALESCE(excluded.loudness_lufs, tracks_catalog.loudness_lufs),
            loudness_tp = COALESCE(excluded.loudness_tp, tracks_catalog.loudness_tp),
            updated_at = excluded.updated_at",
        params![
            uri_str,
            provider,
            track.native_id(),
            track.title,
            artists_json,
            artists_text,
            album_json,
            track.artwork_url,
            duration_ms,
            track.isrc,
            i64::from(track.explicit),
            popularity,
            track.availability.as_db_slug(),
            lufs,
            tp,
            now
        ],
    )?;

    tx.execute("DELETE FROM tracks_fts WHERE track_uri = ?1", params![uri_str])?;
    tx.execute(
        "INSERT INTO tracks_fts (track_uri, title, artists_text) VALUES (?1, ?2, ?3)",
        params![uri_str, track.title, artists_text],
    )?;

    Ok(())
}

/// Upserts a batch of tracks transactionally.
pub fn upsert_tracks(conn: &mut Connection, tracks: &[UnifiedTrack]) -> Result<(), StorageError> {
    if tracks.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction()?;
    for track in tracks {
        upsert_track_tx(&tx, track)?;
    }
    tx.commit()?;
    Ok(())
}

/// Loads a single track from `tracks_catalog`.
pub fn get_track(conn: &Connection, uri: &TrackUri) -> Result<Option<UnifiedTrack>, StorageError> {
    let sql = format!("SELECT {TRACK_SELECT_COLS} FROM tracks_catalog tc WHERE tc.track_uri = ?1");
    let track = conn
        .query_row(&sql, params![uri.to_string()], |row| row_to_track(row, 0))
        .optional()?;
    Ok(track)
}

/// Persists measured integrated loudness (e.g. for SoundCloud tracks after full playback).
pub fn update_track_loudness(
    conn: &Connection,
    uri: &TrackUri,
    loudness: Loudness,
) -> Result<(), StorageError> {
    let now = Utc::now().timestamp();
    conn.execute(
        "UPDATE tracks_catalog
         SET loudness_lufs = ?1, loudness_tp = COALESCE(?2, loudness_tp), updated_at = ?3
         WHERE track_uri = ?4",
        params![
            f64::from(loudness.integrated_lufs),
            loudness.true_peak_db.map(f64::from),
            now,
            uri.to_string()
        ],
    )?;
    Ok(())
}

/// Searches the local `tracks_fts` FTS5 index by title and artist names.
pub fn search_local_fts(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> Result<Vec<UnifiedTrack>, StorageError> {
    let fts_query = build_safe_fts_query(query);
    if fts_query.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }

    let sql = format!(
        "SELECT {TRACK_SELECT_COLS}
         FROM tracks_fts f
         INNER JOIN tracks_catalog tc ON tc.track_uri = f.track_uri
         WHERE tracks_fts MATCH ?1
         ORDER BY bm25(tracks_fts)
         LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let limit_i64 = i64::try_from(limit).unwrap_or(100);
    let rows = stmt.query_map(params![fts_query, limit_i64], |row| row_to_track(row, 0))?;

    let mut results = Vec::new();
    for row in rows {
        results.push(row?);
    }
    Ok(results)
}

fn build_safe_fts_query(raw: &str) -> String {
    let tokens: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .map(str::trim)
        .filter(|tok| !tok.is_empty())
        .map(|tok| format!("\"{tok}\"*"))
        .collect();
    tokens.join(" AND ")
}

// ============================================================================
// Liked Tracks & Optimistic Sync Overlay
// ============================================================================

/// Returns all liked tracks (Yandex + SoundCloud), newest first.
pub fn list_liked_tracks(conn: &Connection) -> Result<Vec<UnifiedTrack>, StorageError> {
    let sql = format!(
        "SELECT {TRACK_SELECT_COLS}
         FROM liked_tracks lt
         INNER JOIN tracks_catalog tc ON tc.track_uri = lt.track_uri
         ORDER BY lt.liked_at DESC, lt.track_uri ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| row_to_track(row, 0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Returns the `HashSet` of currently liked `TrackUri`s.
pub fn liked_uri_set(conn: &Connection) -> Result<HashSet<TrackUri>, StorageError> {
    let mut stmt = conn.prepare("SELECT track_uri FROM liked_tracks")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut set = HashSet::new();
    for row in rows {
        let raw = row?;
        if let Ok(uri) = raw.parse::<TrackUri>() {
            set.insert(uri);
        }
    }
    Ok(set)
}

/// Atomically toggles like status for `track` in `liked_tracks` and coalesces the corresponding
/// Yandex cloud mutation into `sync_outbox` inside the same transaction.
///
/// Returns the new liked state (`true` = liked, `false` = unliked).
pub fn toggle_like_optimistic(
    conn: &mut Connection,
    track: &UnifiedTrack,
) -> Result<bool, StorageError> {
    let tx = conn.transaction()?;
    upsert_track_tx(&tx, track)?;

    let uri_str = track.uri.to_string();
    let already_liked: bool = tx
        .query_row(
            "SELECT 1 FROM liked_tracks WHERE track_uri = ?1",
            params![uri_str],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);

    let now = Utc::now().timestamp();
    let now_liked = !already_liked;

    if now_liked {
        tx.execute(
            "INSERT OR REPLACE INTO liked_tracks (track_uri, provider, liked_at)
             VALUES (?1, ?2, ?3)",
            params![uri_str, provider_slug(track.provider()), now],
        )?;
    } else {
        tx.execute(
            "DELETE FROM liked_tracks WHERE track_uri = ?1",
            params![uri_str],
        )?;
    }

    if track.provider() == ProviderKind::Yandex {
        let incoming = if now_liked {
            OutboxActionType::LikeAdd
        } else {
            OutboxActionType::LikeRemove
        };
        enqueue_like_outbox_tx(&tx, &uri_str, track.native_id(), incoming, now)?;
    }

    tx.commit()?;
    Ok(now_liked)
}

fn enqueue_like_outbox_tx(
    tx: &Transaction<'_>,
    uri_str: &str,
    native_id: &str,
    incoming: OutboxActionType,
    now: i64,
) -> Result<(), StorageError> {
    // Inspect the most recent `pending` like action for this track to coalesce opposites
    let existing: Option<(i64, String)> = tx
        .query_row(
            "SELECT id, action_type FROM sync_outbox
             WHERE coalesce_key = ?1 AND status = 'pending'
               AND action_type IN ('like_add', 'like_remove')
             ORDER BY id DESC LIMIT 1",
            params![uri_str],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    let existing_parsed = existing.and_then(|(id, raw)| Some((id, OutboxActionType::parse(&raw)?)));

    match decide_like_coalesce(existing_parsed, incoming) {
        LikeCoalesceDecision::CancelExisting(existing_id) => {
            tx.execute("DELETE FROM sync_outbox WHERE id = ?1", params![existing_id])?;
        }
        LikeCoalesceDecision::KeepExisting => {}
        LikeCoalesceDecision::InsertNew(action) => {
            let payload = OutboxPayload::Like {
                track_uri: uri_str.to_owned(),
                native_id: native_id.to_owned(),
            };
            let payload_json = serde_json::to_string(&payload)?;
            tx.execute(
                "INSERT INTO sync_outbox (
                    action_type, coalesce_key, target_playlist_id, base_revision,
                    payload_json, status, retry_count, next_attempt_at, last_error, created_at
                ) VALUES (?1, ?2, NULL, NULL, ?3, 'pending', 0, ?4, NULL, ?4)",
                params![action.as_str(), uri_str, payload_json, now],
            )?;
        }
    }

    Ok(())
}

/// Replaces Yandex cloud likes with `server_tracks`, then replays any unconfirmed `pending`/`in_flight`
/// like mutations from `sync_outbox` on top so local user intent is never lost (architecture 8.2).
pub fn apply_yandex_likes_snapshot(
    conn: &mut Connection,
    server_tracks: &[(UnifiedTrack, i64)],
    server_revision: u64,
) -> Result<(), StorageError> {
    let tx = conn.transaction()?;

    for (track, _) in server_tracks {
        upsert_track_tx(&tx, track)?;
    }

    tx.execute("DELETE FROM liked_tracks WHERE provider = 'yandex'", [])?;

    {
        let mut ins = tx.prepare(
            "INSERT OR REPLACE INTO liked_tracks (track_uri, provider, liked_at)
             VALUES (?1, 'yandex', ?2)",
        )?;
        for (track, liked_at) in server_tracks {
            ins.execute(params![track.uri.to_string(), liked_at])?;
        }
    }

    // Overlay unsent local Yandex like mutations in FIFO order
    let pending_ops: Vec<(String, String, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT action_type, coalesce_key, created_at
             FROM sync_outbox
             WHERE status IN ('pending', 'in_flight')
               AND action_type IN ('like_add', 'like_remove')
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        let mut ops = Vec::new();
        for r in rows {
            ops.push(r?);
        }
        ops
    };

    for (action_raw, uri_str, created_at) in pending_ops {
        match OutboxActionType::parse(&action_raw) {
            Some(OutboxActionType::LikeAdd) => {
                // Only insert if track exists in catalog (FK constraint)
                let exists: bool = tx
                    .query_row(
                        "SELECT 1 FROM tracks_catalog WHERE track_uri = ?1",
                        params![uri_str],
                        |_| Ok(true),
                    )
                    .optional()?
                    .unwrap_or(false);
                if exists {
                    tx.execute(
                        "INSERT OR REPLACE INTO liked_tracks (track_uri, provider, liked_at)
                         VALUES (?1, 'yandex', ?2)",
                        params![uri_str, created_at],
                    )?;
                }
            }
            Some(OutboxActionType::LikeRemove) => {
                tx.execute(
                    "DELETE FROM liked_tracks WHERE track_uri = ?1",
                    params![uri_str],
                )?;
            }
            _ => {}
        }
    }

    let now = Utc::now().timestamp();
    tx.execute(
        "INSERT OR REPLACE INTO provider_state (key, value, updated_at) VALUES (?1, ?2, ?3)",
        params!["likes_revision", server_revision.to_string(), now],
    )?;

    tx.commit()?;
    Ok(())
}

// ============================================================================
// Playlists (Hybrid + Yandex Cloud, Fractional Ordering)
// ============================================================================

/// Lists all playlists (hybrid Dore playlists first, then Yandex Cloud playlists).
pub fn list_playlist_summaries(conn: &Connection) -> Result<Vec<PlaylistSummary>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT p.id, p.origin, p.remote_kind, p.remote_revision, p.title, p.description,
                p.cover_url, p.updated_at,
                (SELECT COUNT(*) FROM playlist_items pi WHERE pi.playlist_id = p.id) AS track_count
         FROM playlists p
         ORDER BY CASE p.origin WHEN 'dore_hybrid' THEN 0 ELSE 1 END,
                  p.updated_at DESC, p.title ASC",
    )?;

    let rows = stmt.query_map([], |row| {
        let origin_raw: String = row.get(1)?;
        let rev_opt: Option<i64> = row.get(3)?;
        let updated_ts: i64 = row.get(7)?;
        let count_i64: i64 = row.get(8)?;
        Ok(PlaylistSummary {
            id: row.get(0)?,
            origin: parse_origin(&origin_raw),
            remote_kind: row.get(2)?,
            remote_revision: rev_opt.and_then(|r| u64::try_from(r).ok()),
            title: row.get(4)?,
            description: row.get(5)?,
            cover_url: row.get(6)?,
            track_count: usize::try_from(count_i64.max(0)).unwrap_or(0),
            updated_at: ts_to_utc(updated_ts),
        })
    })?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Loads a full playlist with its ordered items.
pub fn get_playlist(conn: &Connection, playlist_id: &str) -> Result<Option<Playlist>, StorageError> {
    let summary: Option<PlaylistSummary> = conn
        .query_row(
            "SELECT id, origin, remote_kind, remote_revision, title, description, cover_url, updated_at
             FROM playlists WHERE id = ?1",
            params![playlist_id],
            |row| {
                let origin_raw: String = row.get(1)?;
                let rev_opt: Option<i64> = row.get(3)?;
                let updated_ts: i64 = row.get(7)?;
                Ok(PlaylistSummary {
                    id: row.get(0)?,
                    origin: parse_origin(&origin_raw),
                    remote_kind: row.get(2)?,
                    remote_revision: rev_opt.and_then(|r| u64::try_from(r).ok()),
                    title: row.get(4)?,
                    description: row.get(5)?,
                    cover_url: row.get(6)?,
                    track_count: 0,
                    updated_at: ts_to_utc(updated_ts),
                })
            },
        )
        .optional()?;

    let Some(mut summary) = summary else {
        return Ok(None);
    };

    let sql = format!(
        "SELECT pi.id, pi.position_order, pi.added_at, {TRACK_SELECT_COLS}
         FROM playlist_items pi
         INNER JOIN tracks_catalog tc ON tc.track_uri = pi.track_uri
         WHERE pi.playlist_id = ?1
         ORDER BY pi.position_order ASC, pi.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![playlist_id], |row| {
        let item_id: i64 = row.get(0)?;
        let pos_order: f64 = row.get(1)?;
        let added_ts: i64 = row.get(2)?;
        let track = row_to_track(row, 3)?;
        Ok(PlaylistItem {
            id: Some(item_id),
            track,
            position_order: pos_order,
            added_at: ts_to_utc(added_ts),
        })
    })?;

    let mut items = Vec::new();
    for r in rows {
        items.push(r?);
    }
    summary.track_count = items.len();
    Ok(Some(Playlist { summary, items }))
}

/// Creates a new local hybrid Dore playlist.
pub fn create_hybrid_playlist(
    conn: &Connection,
    title: &str,
    description: Option<&str>,
) -> Result<PlaylistSummary, StorageError> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidInput(
            "название плейлиста не может быть пустым".to_owned(),
        ));
    }

    let id = format!("hybrid-{}", Uuid::new_v4());
    let now = Utc::now().timestamp();
    let desc = description
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    conn.execute(
        "INSERT INTO playlists (id, origin, remote_kind, remote_revision, title, description, cover_url, updated_at)
         VALUES (?1, 'dore_hybrid', NULL, NULL, ?2, ?3, NULL, ?4)",
        params![id, trimmed, desc, now],
    )?;

    Ok(PlaylistSummary {
        id,
        origin: PlaylistOrigin::DoreHybrid,
        remote_kind: None,
        remote_revision: None,
        title: trimmed.to_owned(),
        description: desc,
        cover_url: None,
        track_count: 0,
        updated_at: ts_to_utc(now),
    })
}

/// Updates the stored `cover_url` for a playlist.
pub fn update_playlist_cover(
    conn: &Connection,
    playlist_id: &str,
    cover_url: Option<&str>,
) -> Result<(), StorageError> {
    let clean = cover_url
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let now = Utc::now().timestamp();
    conn.execute(
        "UPDATE playlists SET cover_url = ?2, updated_at = ?3 WHERE id = ?1",
        params![playlist_id, clean, now],
    )?;
    Ok(())
}

/// Deletes a local hybrid playlist (refuses deleting cloud Yandex playlists).
pub fn delete_hybrid_playlist(conn: &Connection, playlist_id: &str) -> Result<bool, StorageError> {
    let affected = conn.execute(
        "DELETE FROM playlists WHERE id = ?1 AND origin = 'dore_hybrid'",
        params![playlist_id],
    )?;
    Ok(affected > 0)
}

/// Copies an existing playlist (typically Yandex Cloud) into a new editable hybrid Dore playlist.
pub fn clone_cloud_to_hybrid(
    conn: &mut Connection,
    source_playlist_id: &str,
) -> Result<Playlist, StorageError> {
    let source = get_playlist(conn, source_playlist_id)?
        .ok_or_else(|| StorageError::NotFound(source_playlist_id.to_owned()))?;

    let new_id = format!("hybrid-{}", Uuid::new_v4());
    let new_title = format!("{} (копия Dore)", source.summary.title);
    let now = Utc::now().timestamp();

    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO playlists (id, origin, remote_kind, remote_revision, title, description, cover_url, updated_at)
         VALUES (?1, 'dore_hybrid', NULL, NULL, ?2, ?3, ?4, ?5)",
        params![
            new_id,
            new_title,
            source.summary.description,
            source.summary.cover_url,
            now
        ],
    )?;

    let orders = rebalance_orders(source.items.len());
    {
        let mut ins = tx.prepare(
            "INSERT INTO playlist_items (playlist_id, track_uri, position_order, added_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (item, order) in source.items.iter().zip(orders) {
            ins.execute(params![new_id, item.track.uri.to_string(), order, now])?;
        }
    }
    tx.commit()?;

    get_playlist(conn, &new_id)?.ok_or(StorageError::NotFound(new_id))
}

/// Appends `track` to `playlist_id` (immediately for hybrid playlists; optimistically + outbox for cloud Yandex playlists).
pub fn add_track_to_playlist(
    conn: &mut Connection,
    playlist_id: &str,
    track: &UnifiedTrack,
) -> Result<Playlist, StorageError> {
    let tx = conn.transaction()?;

    let meta: Option<(String, Option<String>, Option<i64>)> = tx
        .query_row(
            "SELECT origin, remote_kind, remote_revision FROM playlists WHERE id = ?1",
            params![playlist_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;

    let (origin_raw, remote_kind, remote_rev) =
        meta.ok_or_else(|| StorageError::NotFound(playlist_id.to_owned()))?;
    let origin = parse_origin(&origin_raw);

    if origin == PlaylistOrigin::YandexCloud && track.provider() != ProviderKind::Yandex {
        return Err(StorageError::InvalidInput(
            "в облачный плейлист Яндекс Музыки можно добавлять только треки Яндекса — скопируйте его в гибридный".to_owned(),
        ));
    }

    upsert_track_tx(&tx, track)?;

    let (count_i64, max_order): (i64, Option<f64>) = tx.query_row(
        "SELECT COUNT(*), MAX(position_order) FROM playlist_items WHERE playlist_id = ?1",
        params![playlist_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let insert_at = usize::try_from(count_i64.max(0)).unwrap_or(0);
    let now = Utc::now().timestamp();

    let next_order = match order_between(max_order, None) {
        Some(o) => o,
        None => {
            rebalance_playlist_items_tx(&tx, playlist_id)?;
            ((insert_at + 1) as f64) * crate::fractional::ORDER_STEP
        }
    };

    tx.execute(
        "INSERT INTO playlist_items (playlist_id, track_uri, position_order, added_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![playlist_id, track.uri.to_string(), next_order, now],
    )?;

    // Update playlist cover if empty + bump updated_at
    tx.execute(
        "UPDATE playlists
         SET cover_url = COALESCE(cover_url, ?1), updated_at = ?2
         WHERE id = ?3",
        params![track.artwork_url, now, playlist_id],
    )?;

    if origin == PlaylistOrigin::YandexCloud
        && let Some(kind) = remote_kind
    {
        let payload = OutboxPayload::PlaylistAdd {
            playlist_id: playlist_id.to_owned(),
            remote_kind: kind,
            insert_at,
            track: PlaylistTrackRef {
                native_id: track.native_id().to_owned(),
                album_id: track.album.as_ref().and_then(|a| a.id.clone()),
            },
        };
        let payload_json = serde_json::to_string(&payload)?;
        tx.execute(
            "INSERT INTO sync_outbox (
                action_type, coalesce_key, target_playlist_id, base_revision,
                payload_json, status, retry_count, next_attempt_at, last_error, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, NULL, ?6)",
            params![
                OutboxActionType::PlaylistAdd.as_str(),
                playlist_id,
                playlist_id,
                remote_rev,
                payload_json,
                now
            ],
        )?;
    }

    tx.commit()?;
    get_playlist(conn, playlist_id)?
        .ok_or_else(|| StorageError::NotFound(playlist_id.to_owned()))
}

/// Removes the item at zero-based `index` from `playlist_id` (and enqueues `playlist_remove` for cloud playlists).
pub fn remove_track_from_playlist(
    conn: &mut Connection,
    playlist_id: &str,
    index: usize,
) -> Result<Playlist, StorageError> {
    let tx = conn.transaction()?;

    let meta: Option<(String, Option<String>, Option<i64>)> = tx
        .query_row(
            "SELECT origin, remote_kind, remote_revision FROM playlists WHERE id = ?1",
            params![playlist_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let (origin_raw, remote_kind, remote_rev) =
        meta.ok_or_else(|| StorageError::NotFound(playlist_id.to_owned()))?;
    let origin = parse_origin(&origin_raw);

    let target: Option<(i64, String, Option<String>)> = {
        let mut stmt = tx.prepare(
            "SELECT pi.id, tc.native_id, tc.album_json
             FROM playlist_items pi
             INNER JOIN tracks_catalog tc ON tc.track_uri = pi.track_uri
             WHERE pi.playlist_id = ?1
             ORDER BY pi.position_order ASC, pi.id ASC
             LIMIT 1 OFFSET ?2",
        )?;
        let offset = i64::try_from(index).unwrap_or(i64::MAX);
        stmt.query_row(params![playlist_id, offset], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?
    };

    let Some((row_id, native_id, album_json)) = target else {
        tx.commit()?;
        return get_playlist(conn, playlist_id)?
            .ok_or_else(|| StorageError::NotFound(playlist_id.to_owned()));
    };

    let now = Utc::now().timestamp();
    tx.execute("DELETE FROM playlist_items WHERE id = ?1", params![row_id])?;
    tx.execute(
        "UPDATE playlists SET updated_at = ?1 WHERE id = ?2",
        params![now, playlist_id],
    )?;

    if origin == PlaylistOrigin::YandexCloud
        && let Some(kind) = remote_kind
    {
        let album_id = album_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Album>(raw).ok())
            .and_then(|a| a.id);
        let payload = OutboxPayload::PlaylistRemove {
            playlist_id: playlist_id.to_owned(),
            remote_kind: kind,
            remove_at: index,
            track: PlaylistTrackRef {
                native_id,
                album_id,
            },
        };
        let payload_json = serde_json::to_string(&payload)?;
        tx.execute(
            "INSERT INTO sync_outbox (
                action_type, coalesce_key, target_playlist_id, base_revision,
                payload_json, status, retry_count, next_attempt_at, last_error, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, NULL, ?6)",
            params![
                OutboxActionType::PlaylistRemove.as_str(),
                playlist_id,
                playlist_id,
                remote_rev,
                payload_json,
                now
            ],
        )?;
    }

    tx.commit()?;
    get_playlist(conn, playlist_id)?
        .ok_or_else(|| StorageError::NotFound(playlist_id.to_owned()))
}

/// Reorders a track inside a hybrid playlist using fractional positioning (auto-rebalancing when needed).
pub fn reorder_hybrid_playlist_track(
    conn: &mut Connection,
    playlist_id: &str,
    from: usize,
    to: usize,
) -> Result<Playlist, StorageError> {
    let tx = conn.transaction()?;

    let origin_raw: Option<String> = tx
        .query_row(
            "SELECT origin FROM playlists WHERE id = ?1",
            params![playlist_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(origin_raw) = origin_raw else {
        return Err(StorageError::NotFound(playlist_id.to_owned()));
    };
    if parse_origin(&origin_raw) != PlaylistOrigin::DoreHybrid {
        return Err(StorageError::InvalidInput(
            "перестановка треков поддерживается только в гибридных плейлистах Dore".to_owned(),
        ));
    }

    let rows: Vec<(i64, f64)> = {
        let mut stmt = tx.prepare(
            "SELECT id, position_order FROM playlist_items
             WHERE playlist_id = ?1
             ORDER BY position_order ASC, id ASC",
        )?;
        let mapped = stmt.query_map(params![playlist_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut list = Vec::new();
        for item in mapped {
            list.push(item?);
        }
        list
    };

    if from < rows.len() && to < rows.len() && from != to {
        let orders: Vec<f64> = rows.iter().map(|(_, ord)| *ord).collect();
        if let Some(new_order) = order_for_move(&orders, from, to) {
            if let Some(&(moved_id, _)) = rows.get(from) {
                tx.execute(
                    "UPDATE playlist_items SET position_order = ?1 WHERE id = ?2",
                    params![new_order, moved_id],
                )?;
            }
        } else {
            // Reorder in memory and assign fresh evenly spaced fractional positions
            let mut ids: Vec<i64> = rows.into_iter().map(|(id, _)| id).collect();
            let moved = ids.remove(from);
            ids.insert(to, moved);
            let fresh = rebalance_orders(ids.len());
            let mut upd = tx.prepare("UPDATE playlist_items SET position_order = ?1 WHERE id = ?2")?;
            for (id, ord) in ids.into_iter().zip(fresh) {
                upd.execute(params![ord, id])?;
            }
        }

        let now = Utc::now().timestamp();
        tx.execute(
            "UPDATE playlists SET updated_at = ?1 WHERE id = ?2",
            params![now, playlist_id],
        )?;
    }

    tx.commit()?;
    get_playlist(conn, playlist_id)?
        .ok_or_else(|| StorageError::NotFound(playlist_id.to_owned()))
}

fn rebalance_playlist_items_tx(tx: &Transaction<'_>, playlist_id: &str) -> Result<(), StorageError> {
    let ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM playlist_items
             WHERE playlist_id = ?1
             ORDER BY position_order ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![playlist_id], |row| row.get(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out
    };
    let fresh = rebalance_orders(ids.len());
    let mut upd = tx.prepare("UPDATE playlist_items SET position_order = ?1 WHERE id = ?2")?;
    for (id, ord) in ids.into_iter().zip(fresh) {
        upd.execute(params![ord, id])?;
    }
    Ok(())
}

/// Synchronizes the list of Yandex cloud playlist headers and returns `remote_kind`s whose contents
/// need to be fetched (new playlist, revision increased, or missing local items when `track_count > 0`).
pub fn sync_yandex_playlist_summaries(
    conn: &mut Connection,
    summaries: &[RemotePlaylistSummary],
) -> Result<Vec<String>, StorageError> {
    let tx = conn.transaction()?;

    // Load current cloud playlist revisions and local item counts
    let mut existing: HashMap<String, (Option<u64>, usize)> = HashMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT p.id, p.remote_revision,
                    (SELECT COUNT(*) FROM playlist_items pi WHERE pi.playlist_id = p.id)
             FROM playlists p
             WHERE p.origin = 'yandex_cloud'",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let rev: Option<i64> = row.get(1)?;
            let cnt: i64 = row.get(2)?;
            Ok((
                id,
                rev.and_then(|r| u64::try_from(r).ok()),
                usize::try_from(cnt.max(0)).unwrap_or(0),
            ))
        })?;
        for r in rows {
            let (id, rev, cnt) = r?;
            existing.insert(id, (rev, cnt));
        }
    }

    let mut seen_ids = HashSet::with_capacity(summaries.len());
    let mut kinds_to_fetch = Vec::new();
    let now = Utc::now().timestamp();

    for remote in summaries {
        let id = format!("yandex:{}", remote.playlist_kind);
        seen_ids.insert(id.clone());

        let (prev_rev, local_cnt) = existing.get(&id).copied().unwrap_or((None, 0));
        let needs_tracks = prev_rev.is_none_or(|r| remote.revision > r)
            || (remote.track_count > 0 && local_cnt == 0);
        if needs_tracks {
            kinds_to_fetch.push(remote.playlist_kind.clone());
        }

        // Preserve previously synced revision until full track list is fetched so an interrupted sync retries!
        let stored_rev = if needs_tracks {
            prev_rev.map(|r| i64::try_from(r).unwrap_or(i64::MAX))
        } else {
            Some(i64::try_from(remote.revision).unwrap_or(i64::MAX))
        };

        let updated_ts = remote.updated_at.map_or(now, |dt| dt.timestamp());
        tx.execute(
            "INSERT INTO playlists (id, origin, remote_kind, remote_revision, title, description, cover_url, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
                 title = excluded.title,
                 description = excluded.description,
                 cover_url = COALESCE(excluded.cover_url, playlists.cover_url),
                 updated_at = excluded.updated_at",
            params![
                id,
                origin_slug(PlaylistOrigin::YandexCloud),
                remote.playlist_kind,
                stored_rev,
                remote.title,
                remote.description,
                remote.cover_url,
                updated_ts
            ],
        )?;
    }

    // Remove cloud playlists that no longer exist on the server (unless they have pending outbox ops)
    for old_id in existing.keys() {
        if !seen_ids.contains(old_id) {
            let has_pending: bool = tx
                .query_row(
                    "SELECT 1 FROM sync_outbox WHERE target_playlist_id = ?1 AND status IN ('pending', 'in_flight') LIMIT 1",
                    params![old_id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if !has_pending {
                tx.execute("DELETE FROM playlists WHERE id = ?1", params![old_id])?;
            }
        }
    }

    tx.commit()?;
    Ok(kinds_to_fetch)
}

/// Replaces the local cached items of a Yandex Cloud playlist with `remote` and updates `remote_revision`,
/// preserving any unconfirmed local `playlist_add`/`playlist_remove` outbox ops on top.
pub fn upsert_yandex_playlist_full(
    conn: &mut Connection,
    remote: &RemotePlaylistFull,
) -> Result<(), StorageError> {
    let tx = conn.transaction()?;
    let id = format!("yandex:{}", remote.summary.playlist_kind);
    let now = Utc::now().timestamp();
    let updated_ts = remote.summary.updated_at.map_or(now, |dt| dt.timestamp());
    let rev_i64 = i64::try_from(remote.summary.revision).unwrap_or(i64::MAX);

    tx.execute(
        "INSERT INTO playlists (id, origin, remote_kind, remote_revision, title, description, cover_url, updated_at)
         VALUES (?1, 'yandex_cloud', ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
             remote_kind = excluded.remote_kind,
             remote_revision = excluded.remote_revision,
             title = excluded.title,
             description = excluded.description,
             cover_url = COALESCE(excluded.cover_url, playlists.cover_url),
             updated_at = excluded.updated_at",
        params![
            id,
            remote.summary.playlist_kind,
            rev_i64,
            remote.summary.title,
            remote.summary.description,
            remote.summary.cover_url,
            updated_ts
        ],
    )?;

    for track in &remote.tracks {
        upsert_track_tx(&tx, track)?;
    }

    // Build effective track URI list = server tracks + pending local outbox overlay
    let mut effective_uris: Vec<String> = remote.tracks.iter().map(|t| t.uri.to_string()).collect();

    let pending_payloads: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT payload_json FROM sync_outbox
             WHERE target_playlist_id = ?1 AND status IN ('pending', 'in_flight')
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![id], |row| row.get(0))?;
        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        list
    };

    for raw in pending_payloads {
        let Ok(payload) = serde_json::from_str::<OutboxPayload>(&raw) else {
            continue;
        };
        match payload {
            OutboxPayload::PlaylistAdd { track, .. } => {
                if let Ok(uri) = TrackUri::yandex(&track.native_id) {
                    let uri_str = uri.to_string();
                    let in_catalog: bool = tx
                        .query_row(
                            "SELECT 1 FROM tracks_catalog WHERE track_uri = ?1",
                            params![uri_str],
                            |_| Ok(true),
                        )
                        .optional()?
                        .unwrap_or(false);
                    if in_catalog {
                        effective_uris.push(uri_str);
                    }
                }
            }
            OutboxPayload::PlaylistRemove { track, .. } => {
                if let Ok(uri) = TrackUri::yandex(&track.native_id) {
                    let uri_str = uri.to_string();
                    if let Some(pos) = effective_uris.iter().position(|u| u == &uri_str) {
                        effective_uris.remove(pos);
                    }
                }
            }
            OutboxPayload::Like { .. } => {}
        }
    }

    tx.execute("DELETE FROM playlist_items WHERE playlist_id = ?1", params![id])?;
    let orders = rebalance_orders(effective_uris.len());
    {
        let mut ins = tx.prepare(
            "INSERT INTO playlist_items (playlist_id, track_uri, position_order, added_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (uri_str, ord) in effective_uris.into_iter().zip(orders) {
            ins.execute(params![id, uri_str, ord, now])?;
        }
    }

    tx.commit()?;
    Ok(())
}

/// Updates the confirmed server `remote_revision` of a Yandex cloud playlist.
pub fn update_playlist_revision(
    conn: &Connection,
    playlist_id: &str,
    new_revision: u64,
) -> Result<(), StorageError> {
    let rev_i64 = i64::try_from(new_revision).unwrap_or(i64::MAX);
    let now = Utc::now().timestamp();
    conn.execute(
        "UPDATE playlists SET remote_revision = ?1, updated_at = ?2 WHERE id = ?3",
        params![rev_i64, now, playlist_id],
    )?;
    Ok(())
}

/// Replaces all items of a hybrid playlist in bulk (e.g. for `GenerateStressPlaylist`).
pub fn replace_hybrid_playlist_tracks(
    conn: &mut Connection,
    playlist_id: &str,
    tracks: &[UnifiedTrack],
) -> Result<Playlist, StorageError> {
    let tx = conn.transaction()?;
    for track in tracks {
        upsert_track_tx(&tx, track)?;
    }
    tx.execute(
        "DELETE FROM playlist_items WHERE playlist_id = ?1",
        params![playlist_id],
    )?;
    let now = Utc::now().timestamp();
    let orders = rebalance_orders(tracks.len());
    {
        let mut ins = tx.prepare(
            "INSERT INTO playlist_items (playlist_id, track_uri, position_order, added_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (track, ord) in tracks.iter().zip(orders) {
            ins.execute(params![playlist_id, track.uri.to_string(), ord, now])?;
        }
    }
    tx.execute(
        "UPDATE playlists SET updated_at = ?1 WHERE id = ?2",
        params![now, playlist_id],
    )?;
    tx.commit()?;
    get_playlist(conn, playlist_id)?
        .ok_or_else(|| StorageError::NotFound(playlist_id.to_owned()))
}

// ============================================================================
// Play History
// ============================================================================

/// Records a playback entry into `play_history` and ensures `track` is cached in `tracks_catalog`.
pub fn record_play(
    conn: &mut Connection,
    track: &UnifiedTrack,
    listened_ms: u64,
) -> Result<(), StorageError> {
    let tx = conn.transaction()?;
    upsert_track_tx(&tx, track)?;
    let now = Utc::now().timestamp();
    let ms = i64::try_from(listened_ms).unwrap_or(i64::MAX);
    tx.execute(
        "INSERT INTO play_history (track_uri, played_at, listened_ms) VALUES (?1, ?2, ?3)",
        params![track.uri.to_string(), now, ms],
    )?;
    tx.commit()?;
    Ok(())
}

/// Returns up to `limit` distinct most recently played tracks.
pub fn recent_tracks(conn: &Connection, limit: usize) -> Result<Vec<UnifiedTrack>, StorageError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {TRACK_SELECT_COLS}
         FROM (
             SELECT track_uri, MAX(played_at) AS last_played, MAX(id) AS last_id
             FROM play_history
             GROUP BY track_uri
             ORDER BY last_played DESC, last_id DESC
             LIMIT ?1
         ) recent
         INNER JOIN tracks_catalog tc ON tc.track_uri = recent.track_uri
         ORDER BY recent.last_played DESC, recent.last_id DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let limit_i64 = i64::try_from(limit).unwrap_or(50);
    let rows = stmt.query_map(params![limit_i64], |row| row_to_track(row, 0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

// ============================================================================
// Sync Outbox
// ============================================================================

/// Resets any `in_flight` rows left behind by an unclean shutdown back to `pending` (architecture 13).
pub fn reset_in_flight_to_pending(conn: &Connection) -> Result<usize, StorageError> {
    let affected = conn.execute(
        "UPDATE sync_outbox SET status = 'pending' WHERE status = 'in_flight'",
        [],
    )?;
    if affected > 0 {
        tracing::info!(
            count = affected,
            "recovered stuck in_flight sync_outbox rows back to pending"
        );
    }
    Ok(affected)
}

/// Claims up to `limit` due `pending` outbox entries (`next_attempt_at <= now_ts`) while enforcing
/// strict FIFO per `coalesce_key` (never claiming a key that already has an `in_flight` entry, and
/// claiming at most the oldest pending row per key so different keys never block each other).
pub fn claim_due_outbox_entries(
    conn: &mut Connection,
    now_ts: i64,
    limit: usize,
) -> Result<Vec<OutboxEntry>, StorageError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let tx = conn.transaction()?;

    // Keys already having an `in_flight` row cannot have a second concurrent operation
    let in_flight_keys: HashSet<String> = {
        let mut stmt =
            tx.prepare("SELECT DISTINCT coalesce_key FROM sync_outbox WHERE status = 'in_flight'")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut set = HashSet::new();
        for r in rows {
            set.insert(r?);
        }
        set
    };

    // Inspect pending rows ordered FIFO by id, picking the head row of each key (if due)
    let candidates: Vec<OutboxEntry> = {
        let mut stmt = tx.prepare(
            "SELECT id, action_type, coalesce_key, target_playlist_id, base_revision,
                    payload_json, status, retry_count, next_attempt_at, last_error, created_at
             FROM sync_outbox
             WHERE status = 'pending'
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], parse_outbox_row)?;
        let mut seen_keys = HashSet::new();
        let mut picked = Vec::new();

        for row in rows {
            let entry = row?;
            if in_flight_keys.contains(&entry.coalesce_key) {
                continue;
            }
            // Only the FIRST pending row for a given coalesce_key may run next (FIFO guarantee)
            if !seen_keys.insert(entry.coalesce_key.clone()) {
                continue;
            }
            if entry.next_attempt_at <= now_ts {
                picked.push(entry);
                if picked.len() >= limit {
                    break;
                }
            }
        }
        picked
    };

    let mut claimed = Vec::with_capacity(candidates.len());
    {
        let mut upd =
            tx.prepare("UPDATE sync_outbox SET status = 'in_flight' WHERE id = ?1")?;
        for mut entry in candidates {
            upd.execute(params![entry.id])?;
            entry.status = OutboxStatus::InFlight;
            claimed.push(entry);
        }
    }

    tx.commit()?;
    Ok(claimed)
}

/// Removes successfully synchronized outbox entries.
pub fn mark_outbox_completed(conn: &mut Connection, ids: &[i64]) -> Result<(), StorageError> {
    if ids.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction()?;
    let mut del = tx.prepare("DELETE FROM sync_outbox WHERE id = ?1")?;
    for &id in ids {
        del.execute(params![id])?;
    }
    drop(del);
    tx.commit()?;
    Ok(())
}

/// Schedules an exponential retry or transitions an outbox entry to `failed` after `MAX_OUTBOX_RETRIES`.
pub fn mark_outbox_retry(
    conn: &Connection,
    id: i64,
    error_msg: &str,
    now_ts: i64,
) -> Result<OutboxStatus, StorageError> {
    let current_retries: Option<i64> = conn
        .query_row(
            "SELECT retry_count FROM sync_outbox WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let next_retries = u32::try_from(current_retries.unwrap_or(0).max(0))
        .unwrap_or(0)
        .saturating_add(1);

    if next_retries >= MAX_OUTBOX_RETRIES {
        conn.execute(
            "UPDATE sync_outbox
             SET status = 'failed', retry_count = ?1, last_error = ?2
             WHERE id = ?3",
            params![i64::from(next_retries), error_msg, id],
        )?;
        Ok(OutboxStatus::Failed)
    } else {
        let next_attempt = now_ts.saturating_add(outbox_backoff_secs(next_retries.saturating_sub(1)));
        conn.execute(
            "UPDATE sync_outbox
             SET status = 'pending', retry_count = ?1, next_attempt_at = ?2, last_error = ?3
             WHERE id = ?4",
            params![i64::from(next_retries), next_attempt, error_msg, id],
        )?;
        Ok(OutboxStatus::Pending)
    }
}

/// Immediately transitions an outbox entry to `failed` (e.g. unresolvable second `RevisionConflict`).
pub fn mark_outbox_failed(
    conn: &Connection,
    id: i64,
    error_msg: &str,
) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE sync_outbox SET status = 'failed', last_error = ?1 WHERE id = ?2",
        params![error_msg, id],
    )?;
    Ok(())
}

/// Returns claimed entries back to `pending` without incrementing `retry_count` (e.g. when `401 Unauthorized` pauses sync).
pub fn release_outbox_to_pending(
    conn: &mut Connection,
    ids: &[i64],
    next_attempt_at: i64,
    last_error: Option<&str>,
) -> Result<(), StorageError> {
    if ids.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction()?;
    let mut upd = tx.prepare(
        "UPDATE sync_outbox
         SET status = 'pending', next_attempt_at = ?1, last_error = COALESCE(?2, last_error)
         WHERE id = ?3",
    )?;
    for &id in ids {
        upd.execute(params![next_attempt_at, last_error, id])?;
    }
    drop(upd);
    tx.commit()?;
    Ok(())
}

/// Counts all `pending` and `in_flight` mutations waiting to synchronize.
pub fn outbox_pending_count(conn: &Connection) -> Result<usize, StorageError> {
    let cnt: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sync_outbox WHERE status IN ('pending', 'in_flight')",
        [],
        |row| row.get(0),
    )?;
    Ok(usize::try_from(cnt.max(0)).unwrap_or(0))
}

/// Lists all permanently failed outbox entries for UI diagnostics/retry.
pub fn list_failed_outbox(conn: &Connection) -> Result<Vec<OutboxEntry>, StorageError> {
    let mut stmt = conn.prepare(
        "SELECT id, action_type, coalesce_key, target_playlist_id, base_revision,
                payload_json, status, retry_count, next_attempt_at, last_error, created_at
         FROM sync_outbox
         WHERE status = 'failed'
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], parse_outbox_row)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn parse_outbox_row(row: &Row<'_>) -> rusqlite::Result<OutboxEntry> {
    let action_raw: String = row.get(1)?;
    let rev_opt: Option<i64> = row.get(4)?;
    let payload_raw: String = row.get(5)?;
    let status_raw: String = row.get(6)?;
    let retry_i64: i64 = row.get(7)?;

    let action_type = OutboxActionType::parse(&action_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown action_type: {action_raw}"),
            )),
        )
    })?;
    let status = OutboxStatus::parse(&status_raw).unwrap_or(OutboxStatus::Pending);
    let payload: OutboxPayload = serde_json::from_str(&payload_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(err),
        )
    })?;

    Ok(OutboxEntry {
        id: row.get(0)?,
        action_type,
        coalesce_key: row.get(2)?,
        target_playlist_id: row.get(3)?,
        base_revision: rev_opt.and_then(|r| u64::try_from(r).ok()),
        payload,
        status,
        retry_count: u32::try_from(retry_i64.max(0)).unwrap_or(0),
        next_attempt_at: row.get(8)?,
        last_error: row.get(9)?,
        created_at: row.get(10)?,
    })
}

// ============================================================================
// Provider State KV (`sc_client_id`, `likes_revision`, `wave_client_from`, etc.)
// ============================================================================

/// Reads a value from `provider_state`.
pub fn get_provider_state(conn: &Connection, key: &str) -> Result<Option<String>, StorageError> {
    let val = conn
        .query_row(
            "SELECT value FROM provider_state WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(val)
}

/// Inserts or updates a value in `provider_state`.
pub fn set_provider_state(
    conn: &Connection,
    key: &str,
    value: &str,
) -> Result<(), StorageError> {
    let now = Utc::now().timestamp();
    conn.execute(
        "INSERT OR REPLACE INTO provider_state (key, value, updated_at) VALUES (?1, ?2, ?3)",
        params![key, value, now],
    )?;
    Ok(())
}

/// Deletes a key from `provider_state`.
pub fn delete_provider_state(conn: &Connection, key: &str) -> Result<(), StorageError> {
    conn.execute("DELETE FROM provider_state WHERE key = ?1", params![key])?;
    Ok(())
}

/// Clears all Yandex cloud-cached data on logout while preserving local hybrid playlists,
/// local SoundCloud likes, and catalog entries referenced by them.
pub fn clear_yandex_cloud_data(conn: &mut Connection) -> Result<(), StorageError> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM liked_tracks WHERE provider = 'yandex'", [])?;
    tx.execute("DELETE FROM playlists WHERE origin = 'yandex_cloud'", [])?;
    tx.execute("DELETE FROM sync_outbox", [])?;
    tx.execute(
        "DELETE FROM provider_state WHERE key = 'likes_revision'",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

/// Persisted local audio track record.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalTrackRecord {
    /// Unified track metadata.
    pub track: UnifiedTrack,
    /// Absolute path on disk.
    pub file_path: std::path::PathBuf,
    /// File size in bytes.
    pub file_size_bytes: u64,
    /// Human-readable codec label (`"FLAC"`, `"MP3"`, etc.).
    pub codec_label: String,
}

/// Inserts or updates a local audio track in `tracks_catalog`, `tracks_fts`, and `local_tracks`.
pub fn upsert_local_track(
    conn: &mut Connection,
    record: &LocalTrackRecord,
) -> Result<(), StorageError> {
    let tx = conn.transaction()?;
    upsert_track_tx(&tx, &record.track)?;
    let now = Utc::now().timestamp();
    let path_str = record.file_path.to_string_lossy().into_owned();
    let size_i64 = i64::try_from(record.file_size_bytes).unwrap_or(i64::MAX);
    tx.execute(
        "INSERT OR REPLACE INTO local_tracks (track_uri, file_path, file_size_bytes, codec_label, added_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            record.track.uri.to_string(),
            path_str,
            size_i64,
            record.codec_label,
            now
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Persisted offline-downloaded track metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineDownloadRecord {
    /// Track URI (`dore://yandex/...` or `dore://soundcloud/...`).
    pub track_uri: TrackUri,
    /// Path to the decrypted/assembled audio file on disk.
    pub file_path: std::path::PathBuf,
    /// File size in bytes.
    pub file_size_bytes: u64,
    /// Codec label (`"FLAC"`, `"AAC"`, `"MP3"`, `"OPUS"`).
    pub codec: String,
    /// Container slug (`"flac"`, `"mp3"`, `"aac"`, `"mp4"`, `"ogg"`).
    pub container: String,
    /// Optional bitrate in kbps.
    pub bitrate_kbps: Option<u32>,
    /// Requested quality label.
    pub quality: String,
    /// UTC timestamp when downloaded.
    pub downloaded_at: DateTime<Utc>,
}

/// Inserts or updates an offline download record along with its `tracks_catalog` entry.
pub fn upsert_offline_download(
    conn: &mut Connection,
    track: &UnifiedTrack,
    record: &OfflineDownloadRecord,
) -> Result<(), StorageError> {
    let tx = conn.transaction()?;
    upsert_track_tx(&tx, track)?;
    let path_str = record.file_path.to_string_lossy().into_owned();
    let size_i64 = i64::try_from(record.file_size_bytes).unwrap_or(i64::MAX);
    let bitrate_i64 = record.bitrate_kbps.map(i64::from);
    let ts = record.downloaded_at.timestamp();
    tx.execute(
        "INSERT OR REPLACE INTO offline_downloads
         (track_uri, file_path, file_size_bytes, codec, container, bitrate_kbps, quality, downloaded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            record.track_uri.to_string(),
            path_str,
            size_i64,
            record.codec,
            record.container,
            bitrate_i64,
            record.quality,
            ts
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Lists all imported local tracks (most recently added first).
pub fn list_local_tracks(conn: &Connection) -> Result<Vec<UnifiedTrack>, StorageError> {
    let sql = format!(
        "SELECT {TRACK_SELECT_COLS}
         FROM local_tracks lt
         JOIN tracks_catalog tc ON tc.track_uri = lt.track_uri
         ORDER BY lt.added_at DESC, lt.track_uri ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| row_to_track(row, 0))?;
    let mut tracks = Vec::new();
    for row in rows {
        tracks.push(row?);
    }
    Ok(tracks)
}

/// Fetches an offline download record by `track_uri`.
pub fn get_offline_download(
    conn: &Connection,
    track_uri: &TrackUri,
) -> Result<Option<OfflineDownloadRecord>, StorageError> {
    let row = conn
        .query_row(
            "SELECT track_uri, file_path, file_size_bytes, codec, container, bitrate_kbps, quality, downloaded_at
             FROM offline_downloads WHERE track_uri = ?1",
            params![track_uri.to_string()],
            |r| {
                let uri_str: String = r.get(0)?;
                let path_str: String = r.get(1)?;
                let size_i64: i64 = r.get(2)?;
                let codec: String = r.get(3)?;
                let container: String = r.get(4)?;
                let bitrate: Option<i64> = r.get(5)?;
                let quality: String = r.get(6)?;
                let ts: i64 = r.get(7)?;
                let parsed_uri = uri_str
                    .parse::<TrackUri>()
                    .unwrap_or_else(|_| track_uri.clone());
                Ok(OfflineDownloadRecord {
                    track_uri: parsed_uri,
                    file_path: std::path::PathBuf::from(path_str),
                    file_size_bytes: u64::try_from(size_i64.max(0)).unwrap_or(0),
                    codec,
                    container,
                    bitrate_kbps: bitrate.and_then(|b| u32::try_from(b).ok()),
                    quality,
                    downloaded_at: ts_to_utc(ts),
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// Lists all offline-downloaded tracks (most recently downloaded first).
pub fn list_offline_tracks(conn: &Connection) -> Result<Vec<UnifiedTrack>, StorageError> {
    let sql = format!(
        "SELECT {TRACK_SELECT_COLS}
         FROM offline_downloads od
         JOIN tracks_catalog tc ON tc.track_uri = od.track_uri
         ORDER BY od.downloaded_at DESC, od.track_uri ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |row| row_to_track(row, 0))?;
    let mut tracks = Vec::new();
    for row in rows {
        tracks.push(row?);
    }
    Ok(tracks)
}

/// Returns `(file_path, codec_label)` for a local track URI if registered.
pub fn get_local_track_path(
    conn: &Connection,
    track_uri: &TrackUri,
) -> Result<Option<(std::path::PathBuf, String)>, StorageError> {
    let row = conn
        .query_row(
            "SELECT file_path, codec_label FROM local_tracks WHERE track_uri = ?1",
            params![track_uri.to_string()],
            |r| {
                let p: String = r.get(0)?;
                let c: String = r.get(1)?;
                Ok((std::path::PathBuf::from(p), c))
            },
        )
        .optional()?;
    Ok(row)
}

/// Removes a local track from `local_tracks`, `liked_tracks`, `playlist_items`, `tracks_fts`, and `tracks_catalog`.
pub fn remove_local_track(conn: &mut Connection, track_uri: &TrackUri) -> Result<bool, StorageError> {
    let uri_str = track_uri.to_string();
    let tx = conn.transaction()?;
    let removed = tx.execute(
        "DELETE FROM local_tracks WHERE track_uri = ?1",
        params![&uri_str],
    )?;
    if removed > 0 {
        tx.execute("DELETE FROM liked_tracks WHERE track_uri = ?1", params![&uri_str])?;
        tx.execute(
            "DELETE FROM playlist_items WHERE track_uri = ?1",
            params![&uri_str],
        )?;
        tx.execute("DELETE FROM play_history WHERE track_uri = ?1", params![&uri_str])?;
        tx.execute("DELETE FROM tracks_fts WHERE track_uri = ?1", params![&uri_str])?;
        tx.execute(
            "DELETE FROM tracks_catalog WHERE track_uri = ?1",
            params![&uri_str],
        )?;
    }
    tx.commit()?;
    Ok(removed > 0)
}

/// Deletes a single offline download record and returns its `file_path` if it existed.
pub fn delete_offline_download(
    conn: &Connection,
    track_uri: &TrackUri,
) -> Result<Option<std::path::PathBuf>, StorageError> {
    let path: Option<String> = conn
        .query_row(
            "SELECT file_path FROM offline_downloads WHERE track_uri = ?1",
            params![track_uri.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    conn.execute(
        "DELETE FROM offline_downloads WHERE track_uri = ?1",
        params![track_uri.to_string()],
    )?;
    Ok(path.map(std::path::PathBuf::from))
}

/// Clears all offline download records and returns all previously tracked `file_path`s.
pub fn clear_all_offline_downloads(
    conn: &Connection,
) -> Result<Vec<std::path::PathBuf>, StorageError> {
    let mut stmt = conn.prepare("SELECT file_path FROM offline_downloads")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut paths = Vec::new();
    for row in rows {
        paths.push(std::path::PathBuf::from(row?));
    }
    conn.execute("DELETE FROM offline_downloads", [])?;
    Ok(paths)
}

/// Returns total bytes used by all tracked offline downloads.
pub fn offline_storage_total_bytes(conn: &Connection) -> Result<u64, StorageError> {
    let total: i64 = conn.query_row(
        "SELECT COALESCE(SUM(file_size_bytes), 0) FROM offline_downloads",
        [],
        |r| r.get(0),
    )?;
    Ok(u64::try_from(total.max(0)).unwrap_or(0))
}
