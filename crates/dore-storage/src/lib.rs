#![forbid(unsafe_code)]
//! SQLite persistence layer: schema migrations, FTS5 catalog search, dedicated writer thread
//! and WAL read pool, daily backups, startup integrity checks with corruption quarantine,
//! fractional playlist ordering, and coalescing sync outbox.

pub mod db;
pub mod error;
pub mod fractional;
pub mod maintenance;
pub mod migrations;
pub mod outbox;
pub mod repo;

pub use db::{Storage, StorageConfig};
pub use error::{StorageError, StorageOpenReport};
pub use fractional::{ORDER_STEP, REBALANCE_EPSILON, order_between, order_for_move, rebalance_orders};
pub use maintenance::{DAILY_BACKUP_INTERVAL_SECS, LAST_BACKUP_AT_KEY, MAX_RETAINED_BACKUPS};
pub use migrations::LATEST_SCHEMA_VERSION;
pub use outbox::{
    LikeCoalesceDecision, MAX_OUTBOX_RETRIES, OutboxActionType, OutboxEntry, OutboxPayload,
    OutboxStatus, decide_like_coalesce, outbox_backoff_secs,
};
pub use repo::{LocalTrackRecord, OfflineDownloadRecord};

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use chrono::Utc;
    use dore_domain::{
        Artist, Loudness, PlaylistOrigin, RemotePlaylistFull, RemotePlaylistSummary,
        TrackAvailability, TrackUri, UnifiedTrack,
    };
    use tempfile::TempDir;

    use super::*;

    fn sample_yandex_track(id: &str, title: &str, artist: &str) -> UnifiedTrack {
        UnifiedTrack {
            uri: TrackUri::yandex(id).unwrap(),
            title: title.to_owned(),
            artists: vec![Artist::named(artist)],
            album: None,
            duration_ms: 200_000,
            artwork_url: None,
            isrc: None,
            explicit: false,
            popularity: Some(100),
            availability: TrackAvailability::Available,
            loudness: Some(Loudness {
                integrated_lufs: -12.5,
                true_peak_db: Some(-0.5),
            }),
        }
    }

    fn sample_sc_track(id: &str, title: &str, artist: &str) -> UnifiedTrack {
        UnifiedTrack {
            uri: TrackUri::soundcloud(id).unwrap(),
            title: title.to_owned(),
            artists: vec![Artist::named(artist)],
            album: None,
            duration_ms: 185_000,
            artwork_url: None,
            isrc: None,
            explicit: false,
            popularity: Some(50),
            availability: TrackAvailability::Available,
            loudness: None,
        }
    }

    #[tokio::test]
    async fn full_repository_lifecycle_fts_outbox_coalescing_and_hybrid_playlists() {
        let tmp = TempDir::new().unwrap();
        let storage = Storage::open(StorageConfig::in_data_dir(tmp.path())).unwrap();
        assert!(!storage.open_report().recovered_from_corruption);
        assert!(storage.open_report().created_backup.is_some());

        let ym1 = sample_yandex_track("101", "Midnight City", "M83");
        let ym2 = sample_yandex_track("102", "Wait", "M83");
        let sc1 = sample_sc_track("9001", "Nightcall Bootleg", "Kavinsky");

        storage
            .upsert_tracks(vec![ym1.clone(), ym2.clone(), sc1.clone()])
            .await
            .unwrap();

        // FTS5 search matches title and artist
        let fts_hits = storage.search_local_fts("M83".to_owned(), 10).await.unwrap();
        assert_eq!(fts_hits.len(), 2);
        let fts_sc = storage
            .search_local_fts("Nightcall".to_owned(), 10)
            .await
            .unwrap();
        assert_eq!(fts_sc.len(), 1);
        assert_eq!(fts_sc[0].uri, sc1.uri);

        // Optimistic like + unlike on same Yandex track coalesces to ZERO outbox rows!
        assert!(storage.toggle_like_optimistic(ym1.clone()).await.unwrap());
        assert_eq!(storage.outbox_pending_count().await.unwrap(), 1);
        assert!(!storage.toggle_like_optimistic(ym1.clone()).await.unwrap());
        assert_eq!(storage.outbox_pending_count().await.unwrap(), 0);

        // Like ym2 (creates outbox entry) and sc1 (local only, no outbox entry)
        assert!(storage.toggle_like_optimistic(ym2.clone()).await.unwrap());
        assert!(storage.toggle_like_optimistic(sc1.clone()).await.unwrap());
        assert_eq!(storage.outbox_pending_count().await.unwrap(), 1);

        // Server snapshot lacking ym2 MUST still keep ym2 liked due to pending outbox overlay!
        storage
            .apply_yandex_likes_snapshot(vec![(ym1.clone(), 1000)], 5)
            .await
            .unwrap();
        let liked_uris = storage.liked_uri_set().await.unwrap();
        assert!(liked_uris.contains(&ym1.uri));
        assert!(liked_uris.contains(&ym2.uri));
        assert!(liked_uris.contains(&sc1.uri));

        // Hybrid playlist mixing YM + SC + fractional reordering
        let hybrid = storage
            .create_hybrid_playlist("Night Mix".to_owned(), Some("Hybrid".to_owned()))
            .await
            .unwrap();
        storage
            .add_track_to_playlist(hybrid.id.clone(), ym1.clone())
            .await
            .unwrap();
        storage
            .add_track_to_playlist(hybrid.id.clone(), sc1.clone())
            .await
            .unwrap();
        storage
            .add_track_to_playlist(hybrid.id.clone(), ym2.clone())
            .await
            .unwrap();

        let reordered = storage
            .reorder_hybrid_playlist_track(hybrid.id.clone(), 2, 0)
            .await
            .unwrap();
        assert_eq!(reordered.items[0].track.uri, ym2.uri);
        assert_eq!(reordered.items[1].track.uri, ym1.uri);
        assert_eq!(reordered.items[2].track.uri, sc1.uri);

        // Play history + measured SoundCloud loudness persistence
        storage
            .record_play(sc1.clone(), 180_000)
            .await
            .unwrap();
        storage
            .update_track_loudness(
                sc1.uri.clone(),
                Loudness {
                    integrated_lufs: -10.8,
                    true_peak_db: Some(-0.1),
                },
            )
            .await
            .unwrap();
        let updated_sc = storage.get_track(sc1.uri.clone()).await.unwrap().unwrap();
        assert!((updated_sc.loudness.unwrap().integrated_lufs - (-10.8)).abs() < 0.01);
        let recent = storage.recent_tracks(10).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].uri, sc1.uri);

        // Cloud playlist sync + clone to hybrid
        let remote_summary = RemotePlaylistSummary {
            playlist_kind: "1001".to_owned(),
            owner_uid: "42".to_owned(),
            title: "Cloud Favs".to_owned(),
            description: None,
            track_count: 1,
            revision: 3,
            cover_url: None,
            updated_at: Some(Utc::now()),
        };
        let to_fetch = storage
            .sync_yandex_playlist_summaries(vec![remote_summary.clone()])
            .await
            .unwrap();
        assert_eq!(to_fetch, vec!["1001".to_owned()]);

        storage
            .upsert_yandex_playlist_full(RemotePlaylistFull {
                summary: remote_summary,
                tracks: vec![ym1.clone()],
            })
            .await
            .unwrap();
        let cloned = storage
            .clone_cloud_to_hybrid("yandex:1001".to_owned())
            .await
            .unwrap();
        assert_eq!(cloned.summary.origin, PlaylistOrigin::DoreHybrid);
        assert_eq!(cloned.items.len(), 1);
    }

    #[tokio::test]
    async fn recovers_stuck_in_flight_outbox_rows_on_restart() {
        let tmp = TempDir::new().unwrap();
        let cfg = StorageConfig::in_data_dir(tmp.path());

        {
            let storage = Storage::open(cfg.clone()).unwrap();
            let ym1 = sample_yandex_track("501", "Track", "Artist");
            storage.toggle_like_optimistic(ym1).await.unwrap();
            let claimed = storage
                .claim_due_outbox_entries(Utc::now().timestamp() + 10, 10)
                .await
                .unwrap();
            assert_eq!(claimed.len(), 1);
            assert_eq!(claimed[0].status, OutboxStatus::InFlight);
            // Simulate abrupt crash while entry is still `in_flight`
        }

        let reopened = Storage::open(cfg).unwrap();
        assert_eq!(reopened.open_report().reset_in_flight_outbox, 1);

        let reclaimed = reopened
            .claim_due_outbox_entries(Utc::now().timestamp() + 10, 10)
            .await
            .unwrap();
        assert_eq!(reclaimed.len(), 1);
    }

    #[tokio::test]
    async fn quarantines_corrupted_db_and_restores_hybrid_playlists_from_backup() {
        let tmp = TempDir::new().unwrap();
        let cfg = StorageConfig::in_data_dir(tmp.path());

        let hybrid_id = {
            let storage = Storage::open(cfg.clone()).unwrap();
            let sc1 = sample_sc_track("777", "Saved Song", "Indie");
            storage.toggle_like_optimistic(sc1.clone()).await.unwrap();
            let pl = storage
                .create_hybrid_playlist("My Precious Hybrid".to_owned(), None)
                .await
                .unwrap();
            storage
                .add_track_to_playlist(pl.id.clone(), sc1)
                .await
                .unwrap();
            // Create a fresh backup containing our hybrid playlist + SC like
            let backup_path = storage.run_backup_now().await.unwrap();
            assert!(backup_path.is_some());
            pl.id
        };

        // Corrupt the primary DB file on disk!
        std::fs::write(&cfg.db_path, b"THIS IS NOT A VALID SQLITE DATABASE HEADER!!!").unwrap();

        // Reopen: should quarantine corrupted file and restore hybrid playlist + SC like from backup
        let recovered = Storage::open(cfg).unwrap();
        assert!(recovered.open_report().recovered_from_corruption);
        assert!(recovered.open_report().quarantined_path.is_some());
        assert!(recovered.open_report().restored_from_backup.is_some());

        let restored_pl = recovered.get_playlist(hybrid_id).await.unwrap().unwrap();
        assert_eq!(restored_pl.summary.title, "My Precious Hybrid");
        assert_eq!(restored_pl.items.len(), 1);
        assert_eq!(
            restored_pl.items[0].track.uri,
            TrackUri::soundcloud("777").unwrap()
        );

        let liked = recovered.liked_uri_set().await.unwrap();
        assert!(liked.contains(&TrackUri::soundcloud("777").unwrap()));
    }

    #[tokio::test]
    async fn local_tracks_crud_and_removal_work() {
        let storage = Storage::open_in_memory().unwrap();
        let uri = TrackUri::local("abc123").unwrap();
        let track = UnifiedTrack {
            uri: uri.clone(),
            title: "My Local Track".to_owned(),
            artists: vec![Artist::named("Local Artist")],
            album: None,
            duration_ms: 120_000,
            artwork_url: None,
            isrc: None,
            explicit: false,
            popularity: None,
            availability: TrackAvailability::Available,
            loudness: None,
        };
        let rec = LocalTrackRecord {
            track: track.clone(),
            file_path: std::path::PathBuf::from("C:/Music/my_track.flac"),
            file_size_bytes: 1_024_000,
            codec_label: "FLAC".to_owned(),
        };
        storage.upsert_local_track(rec).await.unwrap();

        let listed = storage.list_local_tracks().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].uri, uri);

        let path_info = storage.get_local_track_path(uri.clone()).await.unwrap().unwrap();
        assert_eq!(path_info.1, "FLAC");

        assert!(storage.remove_local_track(uri.clone()).await.unwrap());
        assert!(storage.list_local_tracks().await.unwrap().is_empty());
        assert!(storage.get_local_track_path(uri).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn offline_downloads_crud_and_total_bytes_work() {
        let storage = Storage::open_in_memory().unwrap();
        let t1 = sample_yandex_track("801", "Offline One", "Artist");
        let rec = OfflineDownloadRecord {
            track_uri: t1.uri.clone(),
            file_path: std::path::PathBuf::from("C:/offline/ym_801.flac"),
            file_size_bytes: 5_242_880,
            codec: "FLAC".to_owned(),
            container: "flac".to_owned(),
            bitrate_kbps: Some(1000),
            quality: "lossless".to_owned(),
            downloaded_at: Utc::now(),
        };
        storage.upsert_offline_download(t1.clone(), rec).await.unwrap();

        assert_eq!(storage.offline_storage_total_bytes().await.unwrap(), 5_242_880);
        let list = storage.list_offline_tracks().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].uri, t1.uri);
        assert!(storage.get_offline_download(t1.uri.clone()).await.unwrap().is_some());

        let removed_path = storage.delete_offline_download(t1.uri.clone()).await.unwrap();
        assert_eq!(
            removed_path,
            Some(std::path::PathBuf::from("C:/offline/ym_801.flac"))
        );
        assert_eq!(storage.offline_storage_total_bytes().await.unwrap(), 0);
        assert!(storage.list_offline_tracks().await.unwrap().is_empty());
    }
}
