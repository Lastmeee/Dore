//! SoundCloud track title & artist normalization (`"Artist - Title (prod. by X) [Free DL]"`).
//!
//! Strips producer/promo clutter while preserving musical version markers
//! (`Remix`, `Bootleg`, `Sped Up`, `Slowed`, `VIP`, `Live`, etc.) per architecture section 9.

use std::sync::OnceLock;

use dore_domain::Artist;
use regex::Regex;

/// Cleaned title and credited artists extracted from a SoundCloud upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanedScMetadata {
    /// Cleaned track title (preserving remix/version suffixes).
    pub title: String,
    /// Ordered list of credited artists.
    pub artists: Vec<Artist>,
}

fn bracketed_clutter_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\s*[\(\[]\s*(?:prod\.?\s*(?:by\s+)?[^\)\]]+|produced\s+by\s+[^\)\]]+|free\s*(?:dl|download)[^\)\]]*|official\s*(?:audio|video|music\s*video|lyric\s*video|visualizer)|lyric\s*video|visualizer|out\s*now[^\)\]]*|buy\s*link[^\)\]]*|premiere|hq|hd)\s*[\)\]]",
        )
        .ok()
    })
    .as_ref()
}

fn multi_space_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s{2,}").ok()).as_ref()
}

fn artist_split_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\s+(?:feat\.?|ft\.?|w/)\s+|\s*,\s*").ok())
        .as_ref()
}

/// Cleans a raw SoundCloud track title and resolves credited artists from
/// `publisher_metadata.artist`, `"Artist - Title"` patterns, and uploader `username`.
#[must_use]
pub fn clean_soundcloud_metadata(
    raw_title: &str,
    uploader_name: &str,
    uploader_id: Option<&str>,
    uploader_avatar_url: Option<&str>,
    publisher_artist: Option<&str>,
) -> CleanedScMetadata {
    let without_clutter = match bracketed_clutter_regex() {
        Some(re) => re.replace_all(raw_title, "").into_owned(),
        None => raw_title.to_owned(),
    };
    let collapsed = match multi_space_regex() {
        Some(re) => re.replace_all(without_clutter.trim(), " ").into_owned(),
        None => without_clutter,
    };
    let cleaned_full = collapsed.trim();

    let split_pair = split_artist_and_title(cleaned_full);

    if let Some(pub_artist) = publisher_artist.map(str::trim).filter(|s| !s.is_empty()) {
        let final_title = match split_pair {
            Some((left_artist, right_title))
                if left_artist.eq_ignore_ascii_case(pub_artist)
                    || pub_artist
                        .to_ascii_lowercase()
                        .contains(&left_artist.to_ascii_lowercase()) =>
            {
                right_title.to_owned()
            }
            _ => cleaned_full.to_owned(),
        };

        let artists = parse_artist_credits(pub_artist, None, None);
        return CleanedScMetadata {
            title: fallback_if_empty(&final_title, raw_title),
            artists,
        };
    }

    if let Some((left_artist, right_title)) = split_pair {
        let artists = parse_artist_credits(left_artist, None, None);
        if !artists.is_empty() {
            return CleanedScMetadata {
                title: fallback_if_empty(right_title, raw_title),
                artists,
            };
        }
    }

    let fallback_artist_name = if uploader_name.trim().is_empty() {
        "Unknown Artist"
    } else {
        uploader_name.trim()
    };

    CleanedScMetadata {
        title: fallback_if_empty(cleaned_full, raw_title),
        artists: vec![Artist {
            id: uploader_id.map(ToOwned::to_owned),
            name: fallback_artist_name.to_owned(),
            avatar_url: uploader_avatar_url.map(upgrade_soundcloud_artwork_url),
        }],
    }
}

/// Upgrades SoundCloud `-large.` (`100x100`) artwork URLs to `-t500x500.` (`500x500`).
#[must_use]
pub fn upgrade_soundcloud_artwork_url(raw_url: &str) -> String {
    if raw_url.contains("-large.") {
        raw_url.replace("-large.", "-t500x500.")
    } else {
        raw_url.to_owned()
    }
}

fn split_artist_and_title(text: &str) -> Option<(&str, &str)> {
    for sep in [" - ", " – ", " — "] {
        if let Some((left, right)) = text.split_once(sep) {
            let l = left.trim();
            let r = right.trim();
            if !l.is_empty() && !r.is_empty() {
                return Some((l, r));
            }
        }
    }
    None
}

fn parse_artist_credits(
    artist_str: &str,
    default_id: Option<&str>,
    default_avatar: Option<&str>,
) -> Vec<Artist> {
    let parts: Vec<&str> = match artist_split_regex() {
        Some(re) => re
            .split(artist_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect(),
        None => vec![artist_str.trim()],
    };

    if parts.len() <= 1 {
        let trimmed = artist_str.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        return vec![Artist {
            id: default_id.map(ToOwned::to_owned),
            name: trimmed.to_owned(),
            avatar_url: default_avatar.map(upgrade_soundcloud_artwork_url),
        }];
    }

    parts.into_iter().map(Artist::named).collect()
}

fn fallback_if_empty(candidate: &str, raw_fallback: &str) -> String {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        let raw_trimmed = raw_fallback.trim();
        if raw_trimmed.is_empty() {
            "Untitled".to_owned()
        } else {
            raw_trimmed.to_owned()
        }
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn cleans_artist_title_producer_and_promo_tags_while_keeping_remixes() {
        let cleaned = clean_soundcloud_metadata(
            "BONES feat. Eddy Baker - LooseScrew (prod. by Greaf) [Free DL] (Official Audio)",
            "TeamSESH",
            Some("100"),
            None,
            None,
        );

        assert_eq!(cleaned.title, "LooseScrew");
        assert_eq!(cleaned.artists.len(), 2);
        assert_eq!(cleaned.artists[0].name, "BONES");
        assert_eq!(cleaned.artists[1].name, "Eddy Baker");

        // Remixes and sped-up tags MUST be preserved for deduplication separation
        let remix = clean_soundcloud_metadata(
            "Crystal Castles - Kerosene (Sped Up) [prod. Ethan] [OUT NOW]",
            "UploaderX",
            Some("200"),
            None,
            None,
        );
        assert_eq!(remix.title, "Kerosene (Sped Up)");
        assert_eq!(remix.artists[0].name, "Crystal Castles");
    }

    #[test]
    fn falls_back_to_uploader_when_title_has_no_separator() {
        let cleaned = clean_soundcloud_metadata(
            "Midnight Tape Vol. 4 (prod. Nujabes)",
            "LofiStation",
            Some("777"),
            Some("https://i1.sndcdn.com/avatars-001-large.jpg"),
            None,
        );

        assert_eq!(cleaned.title, "Midnight Tape Vol. 4");
        assert_eq!(cleaned.artists.len(), 1);
        assert_eq!(cleaned.artists[0].name, "LofiStation");
        assert_eq!(cleaned.artists[0].id.as_deref(), Some("777"));
        assert_eq!(
            cleaned.artists[0].avatar_url.as_deref(),
            Some("https://i1.sndcdn.com/avatars-001-t500x500.jpg")
        );
    }
}
