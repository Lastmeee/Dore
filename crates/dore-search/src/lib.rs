#![forbid(unsafe_code)]
//! Unified parallel search aggregator, metadata normalization, Jaro-Winkler scoring,
//! and cross-provider deduplication.

pub mod aggregator;
pub mod dedup;
pub mod normalize;
pub mod scoring;

pub use aggregator::{
    ProviderSearchReport, ProviderSearchStatus, SearchAggregator, SearchConfig, SearchError,
    SearchResponse, SearchScope,
};
pub use dedup::{DEDUP_DURATION_TOLERANCE_MS, SearchHit, are_duplicates, deduplicate_and_rank};
pub use normalize::{
    detect_variant_signature, is_distinct_variant, normalize_artists, normalize_dedup_title,
    normalize_isrc, normalize_primary_artist, normalize_text,
};
pub use scoring::score_track;
