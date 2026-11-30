#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Stage D failure scenario: hard-kill the process mid-SQLite-write (`TerminateProcess` / `SIGKILL`)
//! and verify WAL atomicity (`PRAGMA quick_check` ok) + automatic `in_flight` outbox recovery.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use dore_domain::{Artist, TrackAvailability, TrackUri, UnifiedTrack};
use dore_storage::{Storage, StorageConfig};
use tempfile::TempDir;

const CHILD_ENV_KEY: &str = "DORE_KILL_TEST_DATA_DIR";

fn sample_track(n: usize) -> UnifiedTrack {
    UnifiedTrack {
        uri: TrackUri::yandex(format!("kill-{n}")).unwrap(),
        title: format!("Crash Resilient Track #{n}"),
        artists: vec![Artist::named("Dore Stability")],
        album: None,
        duration_ms: 195_000,
        artwork_url: None,
        isrc: None,
        explicit: false,
        popularity: Some(90),
        availability: TrackAvailability::Available,
        loudness: None,
    }
}

/// Child helper invoked in a real OS subprocess by `hard_kill_during_active_wal_writes_recovers_cleanly`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_kill_child_writer() {
    let Ok(dir_str) = std::env::var(CHILD_ENV_KEY) else {
        // Skipped when invoked directly during normal `cargo test` runs
        return;
    };
    let data_dir = PathBuf::from(dir_str);
    let storage = Storage::open(StorageConfig::in_data_dir(&data_dir)).unwrap();

    // 1. Commit a baseline hybrid playlist + claim an `in_flight` Yandex outbox entry
    let pl = storage
        .create_hybrid_playlist("Survives Hard Kill".to_owned(), None)
        .await
        .unwrap();
    for i in 0..5 {
        storage
            .add_track_to_playlist(pl.id.clone(), sample_track(i))
            .await
            .unwrap();
    }
    let like_track = sample_track(999);
    assert!(storage.toggle_like_optimistic(like_track).await.unwrap());
    let claimed = storage
        .claim_due_outbox_entries(chrono::Utc::now().timestamp() + 10, 10)
        .await
        .unwrap();
    assert!(!claimed.is_empty(), "child should hold at least 1 in_flight outbox row");

    // Signal parent that baseline commits + in_flight claim are live and active write storm starts now
    fs::write(data_dir.join("ready.flag"), b"ready").unwrap();

    // 2. Continuously hammer transactional SQLite writes until killed abruptly by parent!
    let mut seq = 100usize;
    loop {
        let track = sample_track(seq);
        let _ = storage.record_play(track, 15_000).await;
        let _ = storage
            .set_provider_state("kill_heartbeat".to_owned(), seq.to_string())
            .await;
        seq = seq.saturating_add(1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_kill_during_active_wal_writes_preserves_integrity_and_recovers_in_flight_outbox() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().to_path_buf();
    let ready_flag = data_dir.join("ready.flag");

    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(exe)
        .args(["--exact", "crash_kill_child_writer", "--nocapture"])
        .env(CHILD_ENV_KEY, &data_dir)
        .spawn()
        .expect("failed spawning child DB writer process");

    // Wait for child to finish baseline commits, claim in_flight outbox, and start write storm
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready_flag.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        ready_flag.exists(),
        "child writer did not signal readiness before timeout"
    );

    // Let active continuous SQLite writes run briefly, then issue a hard OS process kill mid-write!
    std::thread::sleep(Duration::from_millis(120));
    child.kill().expect("failed killing child process mid-write");
    let status = child.wait().expect("failed waiting on killed child");
    assert!(!status.success(), "killed child must terminate abnormally");

    // Reopen database cleanly in parent and verify zero corruption + outbox recovery!
    let reopened = Storage::open(StorageConfig::in_data_dir(&data_dir))
        .expect("WAL SQLite must open cleanly after abrupt process termination");
    let report = reopened.open_report();

    assert!(
        !report.recovered_from_corruption,
        "PRAGMA quick_check must pass cleanly after WAL mid-write kill"
    );
    assert!(
        report.reset_in_flight_outbox >= 1,
        "in_flight outbox rows left by killed process must be reset to pending on restart (got {})",
        report.reset_in_flight_outbox
    );

    // Baseline hybrid playlist and all 5 committed tracks must remain intact
    let summaries = reopened.list_playlist_summaries().await.unwrap();
    let hybrid = summaries
        .iter()
        .find(|p| p.title == "Survives Hard Kill")
        .expect("committed hybrid playlist must survive hard kill");
    let full = reopened.get_playlist(hybrid.id.clone()).await.unwrap().unwrap();
    assert_eq!(full.items.len(), 5);

    // Pending outbox entry must now be claimable again!
    let pending_count = reopened.outbox_pending_count().await.unwrap();
    assert!(pending_count >= 1);
    let reclaimed = reopened
        .claim_due_outbox_entries(chrono::Utc::now().timestamp() + 10, 10)
        .await
        .unwrap();
    assert!(!reclaimed.is_empty());
}
