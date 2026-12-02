//! Cross-provider search deduplication (artist + title + duration ±3s, ISRC)
//! while preserving remixes, sped-up tracks, and bootlegs as separate cards.

use std::cmp::Ordering;

use dore_domain::{ProviderKind, TrackAvailability, UnavailableReason, UnifiedTrack};

use crate::normalize::{
    detect_variant_signature, normalize_artists, normalize_dedup_title, normalize_isrc,
    normalize_primary_artist,
};
use crate::scoring::score_track;

/// Maximum track duration difference for non-ISRC deduplication (`±3 seconds`).
pub const DEDUP_DURATION_TOLERANCE_MS: u64 = 3_000;

/// Single ranked search result card, grouping cross-provider duplicates under `alternates`.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    /// Preferred primary track displayed in the UI and played by default.
    pub track: UnifiedTrack,
    /// Deduplicated alternate copies from other providers (if any).
    pub alternates: Vec<UnifiedTrack>,
    /// Final ranking score used to sort search hits.
    pub score: f64,
}

/// Returns `true` if `a` and `b` represent the same musical recording and should be collapsed
/// into a single search card.
///
/// Rules (architecture section 9):
/// - Identical `TrackUri` -> always duplicate.
/// - Distinct musical variants (`Remix`, `Sped Up`, `Slowed`, `Bootleg`, `VIP`, `Live`, etc.)
///   are **never** collapsed with originals or with different variants.
/// - Matching ISRC on both sides (without conflicting variants) -> duplicate.
/// - Matching normalized artist + normalized title + duration within `±3s` -> duplicate.
#[must_use]
pub fn are_duplicates(a: &UnifiedTrack, b: &UnifiedTrack) -> bool {
    if a.uri == b.uri {
        return true;
    }

    let var_a = detect_variant_signature(&a.title);
    let var_b = detect_variant_signature(&b.title);

    // Originals never merge with remixes/sped-up/bootlegs, and differing remixes stay separate.
    if var_a != var_b {
        return false;
    }

    // Exact ISRC match when both sides report an ISRC
    if let (Some(isrc_a), Some(isrc_b)) = (
        a.isrc.as_deref().and_then(normalize_isrc),
        b.isrc.as_deref().and_then(normalize_isrc),
    ) && isrc_a == isrc_b
    {
        return true;
    }

    // Duration must agree within ±3 seconds when both durations are known
    if a.duration_ms > 0
        && b.duration_ms > 0
        && a.duration_ms.abs_diff(b.duration_ms) > DEDUP_DURATION_TOLERANCE_MS
    {
        return false;
    }

    let title_a = normalize_dedup_title(&a.title);
    let title_b = normalize_dedup_title(&b.title);
    if title_a.is_empty() || title_b.is_empty() {
        return false;
    }

    let titles_match = if var_a.is_some() {
        // For variants (e.g. remixes), require exact normalized title match so distinct remixers stay apart
        title_a == title_b
    } else {
        title_a == title_b || strsim::jaro_winkler(&title_a, &title_b) >= 0.94
    };
    if !titles_match {
        return false;
    }

    artists_match(a, b)
}

fn artists_match(a: &UnifiedTrack, b: &UnifiedTrack) -> bool {
    let full_a = normalize_artists(a);
    let full_b = normalize_artists(b);
    if full_a.is_empty() || full_b.is_empty() {
        return false;
    }
    if full_a == full_b || strsim::jaro_winkler(&full_a, &full_b) >= 0.92 {
        return true;
    }

    // Also allow matching when primary artist matches (e.g. featured artist listed only on one provider)
    if let (Some(pa), Some(pb)) = (normalize_primary_artist(a), normalize_primary_artist(b))
        && (pa == pb || strsim::jaro_winkler(&pa, &pb) >= 0.94)
    {
        return true;
    }

    false
}

/// Scores, deduplicates, and ranks raw tracks from all queried providers.
#[must_use]
pub fn deduplicate_and_rank(
    query: &str,
    tracks: Vec<UnifiedTrack>,
    max_results: usize,
) -> Vec<SearchHit> {
    if max_results == 0 || tracks.is_empty() {
        return Vec::new();
    }

    let mut scored: Vec<(UnifiedTrack, f64)> = tracks
        .into_iter()
        .map(|track| {
            let s = score_track(query, &track);
            (track, s)
        })
        .collect();

    // Sort best candidates first before clustering so the highest-scoring tracks anchor each cluster
    scored.sort_by(|(ta, sa), (tb, sb)| {
        sb.total_cmp(sa)
            .then_with(|| {
                availability_rank(tb.availability).cmp(&availability_rank(ta.availability))
            })
            .then_with(|| ta.uri.cmp(&tb.uri))
    });

    let mut hits: Vec<SearchHit> = Vec::with_capacity(scored.len().min(max_results));

    for (candidate, cand_score) in scored {
        if let Some(existing) = hits
            .iter_mut()
            .find(|h| are_duplicates(&h.track, &candidate))
        {
            if candidate.uri == existing.track.uri
                || existing
                    .alternates
                    .iter()
                    .any(|alt| alt.uri == candidate.uri)
            {
                continue;
            }

            if should_replace_primary(&existing.track, existing.score, &candidate, cand_score) {
                let previous = std::mem::replace(&mut existing.track, candidate);
                existing.alternates.push(previous);
            } else {
                existing.alternates.push(candidate);
            }
            existing.score = existing.score.max(cand_score);
        } else {
            hits.push(SearchHit {
                track: candidate,
                alternates: Vec::new(),
                score: cand_score,
            });
        }
    }

    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| {
                availability_rank(b.track.availability)
                    .cmp(&availability_rank(a.track.availability))
            })
            .then_with(|| a.track.uri.cmp(&b.track.uri))
    });

    hits.truncate(max_results);
    hits
}

fn availability_rank(availability: TrackAvailability) -> u8 {
    match availability {
        TrackAvailability::Available => 3,
        TrackAvailability::Unavailable(UnavailableReason::PreviewOnly) => 2,
        TrackAvailability::Unavailable(_) => 1,
    }
}

fn provider_quality_rank(provider: ProviderKind) -> u8 {
    match provider {
        // Yandex Music provides lossless FLAC + r128 metadata when equally available
        ProviderKind::Yandex => 2,
        ProviderKind::SoundCloud => 1,
        ProviderKind::Local => 0,
    }
}

fn should_replace_primary(
    current: &UnifiedTrack,
    current_score: f64,
    candidate: &UnifiedTrack,
    candidate_score: f64,
) -> bool {
    match availability_rank(candidate.availability).cmp(&availability_rank(current.availability)) {
        Ordering::Greater => return true,
        Ordering::Less => return false,
        Ordering::Equal => {}
    }

    match provider_quality_rank(candidate.provider())
        .cmp(&provider_quality_rank(current.provider()))
    {
        Ordering::Greater => return true,
        Ordering::Less => return false,
        Ordering::Equal => {}
    }

    candidate_score > current_score
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use dore_domain::{Artist, TrackUri};

    use super::*;

    fn mk_track(
        uri: &str,
        artist: &str,
        title: &str,
        duration_ms: u64,
        isrc: Option<&str>,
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
            popularity: None,
            availability: TrackAvailability::Available,
            loudness: None,
        }
    }

    #[test]
    fn merges_cross_provider_duplicates_within_3s_and_by_isrc_but_keeps_remixes_separate() {
        let ym_orig = mk_track("dore://yandex/100", "Kavinsky", "Nightcall", 258_000, None);
        let sc_dup = mk_track(
            "dore://soundcloud/200",
            "Kavinsky",
            "Nightcall",
            256_000,
            None,
        );
        let sc_far_dur = mk_track(
            "dore://soundcloud/201",
            "Kavinsky",
            "Nightcall",
            275_000,
            None,
        );
        let sc_sped_up = mk_track(
            "dore://soundcloud/202",
            "Kavinsky",
            "Nightcall (Sped Up)",
            258_000,
            None,
        );
        let sc_remix = mk_track(
            "dore://soundcloud/203",
            "Kavinsky",
            "Nightcall (Dustin N'Guyen Remix)",
            258_000,
            None,
        );

        assert!(are_duplicates(&ym_orig, &sc_dup));
        assert!(!are_duplicates(&ym_orig, &sc_far_dur));
        assert!(!are_duplicates(&ym_orig, &sc_sped_up));
        assert!(!are_duplicates(&ym_orig, &sc_remix));
        assert!(!are_duplicates(&sc_sped_up, &sc_remix));

        // ISRC deduplication even if duration differs slightly or title has edition formatting
        let ym_isrc = mk_track(
            "dore://yandex/300",
            "Daft Punk",
            "Instant Crush",
            337_000,
            Some("US-QX9-13-00105"),
        );
        let sc_isrc = mk_track(
            "dore://soundcloud/400",
            "Daft Punk",
            "Instant Crush (feat. Julian Casablancas)",
            339_500,
            Some("USQX91300105"),
        );
        assert!(are_duplicates(&ym_isrc, &sc_isrc));

        let ranked = deduplicate_and_rank(
            "kavinsky nightcall",
            vec![sc_dup, ym_orig, sc_sped_up, sc_remix],
            10,
        );
        assert_eq!(ranked.len(), 3);
        // Primary prefers Yandex for lossless, with SoundCloud duplicate stored in alternates
        assert_eq!(ranked[0].track.uri.to_string(), "dore://yandex/100");
        assert_eq!(ranked[0].alternates.len(), 1);
        assert_eq!(
            ranked[0].alternates[0].uri.to_string(),
            "dore://soundcloud/200"
        );
    }
}
