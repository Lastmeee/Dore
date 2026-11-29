#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Mock-provider tests for `dore-search`:
//! - One provider times out or is degraded (`CircuitOpen`) while the other succeeds
//! - Both providers return empty results (and empty query short-circuits)
//! - Cross-provider deduplication (artist + title + duration ±3s, ISRC) while preserving remixes/sped-up
//! - Parallel execution timing & superseding cancellation (`search_latest`)
//! - Tab filtering (`SearchScope::Only(...)`)

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dore_domain::{
    Artist, MusicProvider, ProviderError, ProviderKind, QualityPreference, ResolvedStream,
    TrackAvailability, TrackUri, UnavailableReason, UnifiedTrack,
};
use dore_search::{ProviderSearchStatus, SearchAggregator, SearchConfig, SearchError, SearchScope};

#[derive(Clone)]
enum MockBehavior {
    Tracks(Vec<UnifiedTrack>),
    DelayThenTracks(Duration, Vec<UnifiedTrack>),
    Fail(ProviderError),
}

struct MockMusicProvider {
    kind: ProviderKind,
    behavior: MockBehavior,
    calls: Arc<AtomicUsize>,
}

impl MockMusicProvider {
    fn new(kind: ProviderKind, behavior: MockBehavior) -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                kind,
                behavior,
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

#[async_trait]
impl MusicProvider for MockMusicProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn search_tracks(
        &self,
        _query: &str,
        limit: usize,
    ) -> Result<Vec<UnifiedTrack>, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.behavior {
            MockBehavior::Tracks(tracks) => Ok(tracks.iter().take(limit).cloned().collect()),
            MockBehavior::DelayThenTracks(delay, tracks) => {
                tokio::time::sleep(*delay).await;
                Ok(tracks.iter().take(limit).cloned().collect())
            }
            MockBehavior::Fail(err) => Err(err.clone()),
        }
    }

    async fn get_tracks(&self, _native_ids: &[String]) -> Result<Vec<UnifiedTrack>, ProviderError> {
        Ok(Vec::new())
    }

    async fn resolve_stream(
        &self,
        _native_id: &str,
        _quality: QualityPreference,
    ) -> Result<ResolvedStream, ProviderError> {
        Err(ProviderError::NotFound)
    }
}

fn make_track(
    uri: &str,
    artist: &str,
    title: &str,
    duration_ms: u64,
    isrc: Option<&str>,
    availability: TrackAvailability,
    popularity: Option<u64>,
) -> UnifiedTrack {
    UnifiedTrack {
        uri: uri.parse::<TrackUri>().unwrap(),
        title: title.to_owned(),
        artists: vec![Artist::named(artist)],
        album: None,
        duration_ms,
        artwork_url: None,
        isrc: isrc.map(ToOwned::to_owned),
        explicit: false,
        popularity,
        availability,
        loudness: None,
    }
}

#[tokio::test]
async fn one_provider_times_out_or_degrades_without_breaking_the_other() {
    let (ym, _) = MockMusicProvider::new(
        ProviderKind::Yandex,
        MockBehavior::Tracks(vec![make_track(
            "dore://yandex/10",
            "Кино",
            "Группа крови",
            285_000,
            None,
            TrackAvailability::Available,
            None,
        )]),
    );
    let (sc_slow, _) = MockMusicProvider::new(
        ProviderKind::SoundCloud,
        MockBehavior::DelayThenTracks(Duration::from_millis(500), vec![]),
    );

    let agg = SearchAggregator::new(
        vec![ym, sc_slow],
        SearchConfig {
            per_provider_timeout: Duration::from_millis(80),
            per_provider_limit: 20,
            max_results: 20,
        },
    );

    let started = Instant::now();
    let resp = agg
        .search_latest("группа крови", SearchScope::All)
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_millis(250));
    assert_eq!(resp.hits.len(), 1);
    assert_eq!(resp.hits[0].track.uri.to_string(), "dore://yandex/10");

    let ym_status = resp
        .providers
        .iter()
        .find(|p| p.provider == ProviderKind::Yandex)
        .unwrap();
    let sc_status = resp
        .providers
        .iter()
        .find(|p| p.provider == ProviderKind::SoundCloud)
        .unwrap();
    assert_eq!(ym_status.status, ProviderSearchStatus::Ok { fetched: 1 });
    assert_eq!(sc_status.status, ProviderSearchStatus::TimedOut);

    // Also test CircuitOpen degradation on Yandex while SoundCloud succeeds
    let (ym_down, _) = MockMusicProvider::new(
        ProviderKind::Yandex,
        MockBehavior::Fail(ProviderError::CircuitOpen),
    );
    let (sc_ok, _) = MockMusicProvider::new(
        ProviderKind::SoundCloud,
        MockBehavior::Tracks(vec![make_track(
            "dore://soundcloud/77",
            "BONES",
            "HDMI",
            141_000,
            None,
            TrackAvailability::Available,
            Some(9_000_000),
        )]),
    );

    let agg2 = SearchAggregator::new(vec![ym_down, sc_ok], SearchConfig::default());
    let resp2 = agg2
        .search_latest("bones hdmi", SearchScope::All)
        .await
        .unwrap();
    assert_eq!(resp2.hits.len(), 1);
    assert_eq!(resp2.hits[0].track.uri.to_string(), "dore://soundcloud/77");
    let ym_report = resp2
        .providers
        .iter()
        .find(|p| p.provider == ProviderKind::Yandex)
        .unwrap();
    assert_eq!(
        ym_report.status,
        ProviderSearchStatus::Degraded(ProviderError::CircuitOpen)
    );
}

#[tokio::test]
async fn handles_both_empty_and_empty_query_short_circuit() {
    let (ym, ym_calls) = MockMusicProvider::new(ProviderKind::Yandex, MockBehavior::Tracks(vec![]));
    let (sc, sc_calls) =
        MockMusicProvider::new(ProviderKind::SoundCloud, MockBehavior::Tracks(vec![]));

    let agg = SearchAggregator::new(vec![ym, sc], SearchConfig::default());

    // Whitespace-only query skips all providers without invoking them
    let blank = agg.search_latest("   ", SearchScope::All).await.unwrap();
    assert!(blank.hits.is_empty());
    assert_eq!(ym_calls.load(Ordering::SeqCst), 0);
    assert_eq!(sc_calls.load(Ordering::SeqCst), 0);

    // Both providers return empty list -> clean empty result with Ok(0) reports
    let empty = agg
        .search_latest("nonexistent track zzz", SearchScope::All)
        .await
        .unwrap();
    assert!(empty.hits.is_empty());
    assert_eq!(ym_calls.load(Ordering::SeqCst), 1);
    assert_eq!(sc_calls.load(Ordering::SeqCst), 1);
    assert!(
        empty
            .providers
            .iter()
            .all(|p| p.status == ProviderSearchStatus::Ok { fetched: 0 })
    );
}

#[tokio::test]
async fn deduplicates_originals_by_metadata_and_isrc_while_keeping_remixes_and_scope_filters() {
    let (ym, ym_calls) = MockMusicProvider::new(
        ProviderKind::Yandex,
        MockBehavior::Tracks(vec![
            make_track(
                "dore://yandex/1",
                "Kavinsky",
                "Nightcall",
                258_000,
                Some("FR-UM7-10-00123"),
                TrackAvailability::Available,
                None,
            ),
            make_track(
                "dore://yandex/2",
                "Kavinsky",
                "Nightcall (Unavailable)",
                258_000,
                None,
                TrackAvailability::Unavailable(UnavailableReason::Region),
                None,
            ),
        ]),
    );
    let (sc, sc_calls) = MockMusicProvider::new(
        ProviderKind::SoundCloud,
        MockBehavior::Tracks(vec![
            // Duplicate of Yandex #1 (within 2s and same ISRC)
            make_track(
                "dore://soundcloud/10",
                "Kavinsky",
                "Nightcall",
                256_500,
                Some("FRUM71000123"),
                TrackAvailability::Available,
                Some(20_000_000),
            ),
            // Sped-up version -> MUST remain separate card
            make_track(
                "dore://soundcloud/11",
                "Kavinsky",
                "Nightcall (Sped Up)",
                210_000,
                None,
                TrackAvailability::Available,
                Some(3_000_000),
            ),
            // Remix with same duration -> MUST remain separate card
            make_track(
                "dore://soundcloud/12",
                "Kavinsky",
                "Nightcall (Breakbot Remix)",
                258_000,
                None,
                TrackAvailability::Available,
                Some(1_000_000),
            ),
            // Preview-only duplicate -> ranks below full tracks
            make_track(
                "dore://soundcloud/13",
                "Kavinsky",
                "Nightcall Preview",
                30_000,
                None,
                TrackAvailability::Unavailable(UnavailableReason::PreviewOnly),
                Some(50_000_000),
            ),
        ]),
    );

    let agg = SearchAggregator::new(vec![ym, sc], SearchConfig::default());
    let resp = agg
        .search_latest("kavinsky nightcall", SearchScope::All)
        .await
        .unwrap();

    // 6 raw tracks -> 1 merged original (ym/1 + sc/10) + sped up + remix + preview + region-locked = 5 cards
    assert_eq!(resp.hits.len(), 5);
    assert_eq!(resp.hits[0].track.uri.to_string(), "dore://yandex/1");
    assert_eq!(resp.hits[0].alternates.len(), 1);
    assert_eq!(
        resp.hits[0].alternates[0].uri.to_string(),
        "dore://soundcloud/10"
    );

    // Ensure sped-up and remix survived as separate cards
    let uris: Vec<String> = resp.hits.iter().map(|h| h.track.uri.to_string()).collect();
    assert!(uris.contains(&"dore://soundcloud/11".to_owned()));
    assert!(uris.contains(&"dore://soundcloud/12".to_owned()));

    // Unavailable / preview tracks must sit after all available tracks
    assert_eq!(
        resp.hits[0].track.availability,
        TrackAvailability::Available
    );
    assert_eq!(
        resp.hits[1].track.availability,
        TrackAvailability::Available
    );
    assert_eq!(
        resp.hits[2].track.availability,
        TrackAvailability::Available
    );
    assert!(!resp.hits[3].track.availability.is_full_track());
    assert!(!resp.hits[4].track.availability.is_full_track());

    // Scope filtering (`Only(SoundCloud)`) must NOT query Yandex
    let ym_before = ym_calls.load(Ordering::SeqCst);
    let sc_before = sc_calls.load(Ordering::SeqCst);
    let sc_only = agg
        .search_latest("kavinsky", SearchScope::Only(ProviderKind::SoundCloud))
        .await
        .unwrap();
    assert_eq!(ym_calls.load(Ordering::SeqCst), ym_before);
    assert_eq!(sc_calls.load(Ordering::SeqCst), sc_before + 1);
    assert!(
        sc_only
            .hits
            .iter()
            .all(|h| h.track.provider() == ProviderKind::SoundCloud)
    );
}

#[tokio::test]
async fn supersedes_in_flight_search_on_newer_query_and_runs_providers_in_parallel() {
    let (ym, _) = MockMusicProvider::new(
        ProviderKind::Yandex,
        MockBehavior::DelayThenTracks(
            Duration::from_millis(80),
            vec![make_track(
                "dore://yandex/50",
                "Daft Punk",
                "Veridis Quo",
                345_000,
                None,
                TrackAvailability::Available,
                None,
            )],
        ),
    );
    let (sc, _) = MockMusicProvider::new(
        ProviderKind::SoundCloud,
        MockBehavior::DelayThenTracks(
            Duration::from_millis(80),
            vec![make_track(
                "dore://soundcloud/51",
                "Daft Punk",
                "Voyager",
                227_000,
                None,
                TrackAvailability::Available,
                None,
            )],
        ),
    );

    let agg = Arc::new(SearchAggregator::new(vec![ym, sc], SearchConfig::default()));

    // 1. Verify parallelism: two 80ms providers finish together in ~80-130ms, well below 160ms
    let par_start = Instant::now();
    let par_resp = agg
        .search_latest("daft punk", SearchScope::All)
        .await
        .unwrap();
    assert_eq!(par_resp.hits.len(), 2);
    assert!(par_start.elapsed() < Duration::from_millis(150));

    // 2. Verify superseding cancellation: start query 1, then issue query 2 after 20ms -> query 1 is cancelled!
    let agg_clone = Arc::clone(&agg);
    let first_task =
        tokio::spawn(async move { agg_clone.search_latest("old query", SearchScope::All).await });

    tokio::time::sleep(Duration::from_millis(20)).await;
    let second_res = agg
        .search_latest("daft punk veridis quo", SearchScope::All)
        .await;

    let first_res = first_task.await.unwrap();
    assert_eq!(first_res, Err(SearchError::Cancelled));
    assert!(second_res.is_ok());
}
