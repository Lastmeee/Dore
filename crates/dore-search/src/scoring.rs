//! Track relevance scoring: Jaro-Winkler similarity, token coverage, track completeness,
//! and logarithmic popularity weighting (architecture section 9).

use dore_domain::{TrackAvailability, UnavailableReason, UnifiedTrack};

use crate::normalize::{normalize_artists, normalize_text};

/// Computes a composite relevance score for `track` given `query`.
///
/// Higher scores rank earlier in unified search results. Full playable tracks strongly
/// outrank 30-second previews (`PreviewOnly`) and DRM/region-restricted tracks.
#[must_use]
pub fn score_track(query: &str, track: &UnifiedTrack) -> f64 {
    let q_norm = normalize_text(query);
    if q_norm.is_empty() {
        return availability_score(track.availability) + popularity_bonus(track.popularity);
    }

    let title_norm = normalize_text(&track.title);
    let artists_norm = normalize_artists(track);
    let artist_title = join_non_empty(&artists_norm, &title_norm);
    let title_artist = join_non_empty(&title_norm, &artists_norm);

    let jw_artist_title = strsim::jaro_winkler(&q_norm, &artist_title);
    let jw_title_artist = strsim::jaro_winkler(&q_norm, &title_artist);
    let jw_title = strsim::jaro_winkler(&q_norm, &title_norm) * 0.98;
    let jw_artist = strsim::jaro_winkler(&q_norm, &artists_norm) * 0.90;

    let text_similarity = jw_artist_title
        .max(jw_title_artist)
        .max(jw_title)
        .max(jw_artist);

    let token_bonus = token_coverage_bonus(&q_norm, &artist_title);
    let exact_bonus = if title_norm == q_norm || artist_title == q_norm || title_artist == q_norm {
        0.15
    } else if title_norm.contains(&q_norm) || artist_title.contains(&q_norm) {
        0.07
    } else {
        0.0
    };

    text_similarity
        + token_bonus
        + exact_bonus
        + availability_score(track.availability)
        + popularity_bonus(track.popularity)
}

fn join_non_empty(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => String::new(),
        (true, false) => b.to_owned(),
        (false, true) => a.to_owned(),
        (false, false) => format!("{a} {b}"),
    }
}

fn token_coverage_bonus(query_norm: &str, candidate_norm: &str) -> f64 {
    let query_tokens: Vec<&str> = query_norm.split_whitespace().collect();
    if query_tokens.is_empty() {
        return 0.0;
    }

    let cand_tokens: Vec<&str> = candidate_norm.split_whitespace().collect();
    let matched = query_tokens
        .iter()
        .filter(|&&qt| {
            cand_tokens
                .iter()
                .any(|&ct| ct == qt || ct.starts_with(qt) || (qt.len() >= 4 && ct.contains(qt)))
        })
        .count();

    let ratio = (matched as f64) / (query_tokens.len() as f64);
    ratio * 0.22
}

fn availability_score(availability: TrackAvailability) -> f64 {
    match availability {
        TrackAvailability::Available => 0.25,
        TrackAvailability::Unavailable(UnavailableReason::PreviewOnly) => -0.35,
        TrackAvailability::Unavailable(
            UnavailableReason::DrmProtected
            | UnavailableReason::Region
            | UnavailableReason::SubscriptionRequired
            | UnavailableReason::Removed,
        ) => -0.55,
    }
}

fn popularity_bonus(popularity: Option<u64>) -> f64 {
    match popularity {
        Some(pop) if pop > 0 => {
            let scaled = ((pop as f64) + 1.0).log10() / 9.0;
            scaled.clamp(0.0, 1.0) * 0.08
        }
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use dore_domain::{Artist, TrackUri};

    use super::*;

    fn sample_track(
        uri: &str,
        artist: &str,
        title: &str,
        availability: TrackAvailability,
        popularity: Option<u64>,
    ) -> UnifiedTrack {
        UnifiedTrack {
            uri: uri.parse::<TrackUri>().unwrap(),
            title: title.to_owned(),
            artists: vec![Artist::named(artist)],
            album: None,
            duration_ms: 210_000,
            artwork_url: None,
            isrc: None,
            explicit: false,
            popularity,
            availability,
            loudness: None,
        }
    }

    #[test]
    fn full_track_outranks_preview_and_drm_even_with_same_title() {
        let full = sample_track(
            "dore://yandex/1",
            "Kavinsky",
            "Nightcall",
            TrackAvailability::Available,
            None,
        );
        let preview = sample_track(
            "dore://soundcloud/2",
            "Kavinsky",
            "Nightcall",
            TrackAvailability::Unavailable(UnavailableReason::PreviewOnly),
            Some(50_000_000),
        );
        let drm = sample_track(
            "dore://soundcloud/3",
            "Kavinsky",
            "Nightcall",
            TrackAvailability::Unavailable(UnavailableReason::DrmProtected),
            Some(99_000_000),
        );

        let s_full = score_track("kavinsky nightcall", &full);
        let s_prev = score_track("kavinsky nightcall", &preview);
        let s_drm = score_track("kavinsky nightcall", &drm);

        assert!(s_full > s_prev);
        assert!(s_prev > s_drm);
    }

    #[test]
    fn popularity_breaks_ties_between_equally_relevant_tracks() {
        let popular = sample_track(
            "dore://soundcloud/10",
            "BONES",
            "CtrlAltDelete",
            TrackAvailability::Available,
            Some(15_000_000),
        );
        let obscure = sample_track(
            "dore://soundcloud/11",
            "BONES",
            "CtrlAltDelete",
            TrackAvailability::Available,
            Some(50),
        );

        assert!(
            score_track("bones ctrlaltdelete", &popular)
                > score_track("bones ctrlaltdelete", &obscure)
        );
    }
}
