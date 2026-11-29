//! Text normalization, ISRC canonicalization, and remix/version classification
//! so remixes, sped-up tracks, and bootlegs remain distinct search cards.

use dore_domain::UnifiedTrack;

/// Keywords that mark a track as an alternate musical version (remix, bootleg, sped-up, etc.)
/// rather than the canonical original release.
const VARIANT_KEYWORDS: &[&str] = &[
    "remix",
    "rmx",
    "bootleg",
    "flip",
    "vip",
    "sped up",
    "speed up",
    "slowed",
    "reverb",
    "nightcore",
    "mashup",
    "cover",
    "live",
    "acoustic",
    "instrumental",
    "karaoke",
    "acapella",
    "a capella",
    "rework",
    "edit",
    "dub",
    "extended",
    "club mix",
    "chopped",
    "screwed",
    "8d",
];

/// Normalizes a search string, title, or artist name for fuzzy matching and deduplication:
/// - Unicode lowercase
/// - Cyrillic `ё` folded to `е`
/// - `&` normalized to space-separated `and`? Kept stripped/unified as whitespace for clean cross-provider matching
/// - All non-alphanumeric punctuation collapsed into single ASCII spaces
#[must_use]
pub fn normalize_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;

    for ch in raw.chars().flat_map(char::to_lowercase) {
        let folded = match ch {
            'ё' => 'е',
            other => other,
        };

        if folded.is_alphanumeric() {
            out.push(folded);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }

    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Canonicalizes an ISRC string by keeping only ASCII alphanumeric characters in uppercase
/// (e.g. `"RU-A01-26-00001"` -> `"RUA012600001"`).
#[must_use]
pub fn normalize_isrc(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if cleaned.len() >= 8 {
        Some(cleaned)
    } else {
        None
    }
}

/// Detects whether a track title represents a remix, sped-up, slowed, bootleg, VIP, live,
/// acoustic, or other distinct musical variant, returning a normalized variant signature if so.
#[must_use]
pub fn detect_variant_signature(raw_title: &str) -> Option<String> {
    let normalized = normalize_text(raw_title);
    if normalized.is_empty() {
        return None;
    }

    // Check explicit bracketed/parenthesized segments first (e.g. `(Dustin N'Guyen Remix)`, `[Sped Up]`)
    for segment in extract_bracketed_segments(raw_title) {
        let seg_norm = normalize_text(segment);
        if contains_variant_keyword(&seg_norm) {
            return Some(seg_norm);
        }
    }

    // Also inspect unbracketed titles such as `"Kerosene Sped Up"` or `"Track Name Remix"`
    let matched: Vec<&str> = VARIANT_KEYWORDS
        .iter()
        .copied()
        .filter(|kw| contains_whole_phrase(&normalized, kw))
        .collect();

    if matched.is_empty() {
        None
    } else {
        Some(matched.join(" "))
    }
}

/// Returns `true` if `raw_title` denotes a remix, sped-up, slowed, bootleg, or other distinct version.
#[must_use]
pub fn is_distinct_variant(raw_title: &str) -> bool {
    detect_variant_signature(raw_title).is_some()
}

/// Normalizes a track's credited artists into a single comparison string.
#[must_use]
pub fn normalize_artists(track: &UnifiedTrack) -> String {
    let joined = track
        .artists
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    normalize_text(&joined)
}

/// Returns the normalized name of the primary (first) artist, if present.
#[must_use]
pub fn normalize_primary_artist(track: &UnifiedTrack) -> Option<String> {
    track
        .artists
        .first()
        .map(|a| normalize_text(&a.name))
        .filter(|s| !s.is_empty())
}

/// Strips neutral parenthetical release annotations such as `(Remastered)` or `(feat. X)`
/// from non-variant titles while keeping remix/bootleg/sped-up segments intact.
#[must_use]
pub fn normalize_dedup_title(raw_title: &str) -> String {
    if is_distinct_variant(raw_title) {
        return normalize_text(raw_title);
    }

    let mut stripped = String::with_capacity(raw_title.len());
    let mut depth_paren: usize = 0;
    let mut depth_bracket: usize = 0;
    let mut current_group = String::new();

    for ch in raw_title.chars() {
        match ch {
            '(' if depth_bracket == 0 => {
                if depth_paren == 0 {
                    current_group.clear();
                } else {
                    current_group.push(ch);
                }
                depth_paren = depth_paren.saturating_add(1);
            }
            ')' if depth_bracket == 0 && depth_paren > 0 => {
                depth_paren -= 1;
                if depth_paren == 0 {
                    if !is_neutral_edition_tag(&current_group) {
                        stripped.push(' ');
                        stripped.push_str(&current_group);
                        stripped.push(' ');
                    }
                    current_group.clear();
                } else {
                    current_group.push(ch);
                }
            }
            '[' if depth_paren == 0 => {
                if depth_bracket == 0 {
                    current_group.clear();
                } else {
                    current_group.push(ch);
                }
                depth_bracket = depth_bracket.saturating_add(1);
            }
            ']' if depth_paren == 0 && depth_bracket > 0 => {
                depth_bracket -= 1;
                if depth_bracket == 0 {
                    if !is_neutral_edition_tag(&current_group) {
                        stripped.push(' ');
                        stripped.push_str(&current_group);
                        stripped.push(' ');
                    }
                    current_group.clear();
                } else {
                    current_group.push(ch);
                }
            }
            _ => {
                if depth_paren > 0 || depth_bracket > 0 {
                    current_group.push(ch);
                } else {
                    stripped.push(ch);
                }
            }
        }
    }

    if !current_group.is_empty() {
        stripped.push(' ');
        stripped.push_str(&current_group);
    }

    normalize_text(&stripped)
}

fn is_neutral_edition_tag(group: &str) -> bool {
    let norm = normalize_text(group);
    norm.starts_with("feat ")
        || norm.starts_with("ft ")
        || norm.contains("remaster")
        || norm == "explicit"
        || norm == "clean"
        || norm == "original mix"
        || norm == "album version"
}

fn extract_bracketed_segments(text: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start_idx: Option<(usize, char)> = None;

    for (byte_idx, ch) in text.char_indices() {
        match (start_idx, ch) {
            (None, '(') => start_idx = Some((byte_idx.saturating_add(1), ')')),
            (None, '[') => start_idx = Some((byte_idx.saturating_add(1), ']')),
            (Some((s, closing)), c) if c == closing => {
                if let Some(seg) = text.get(s..byte_idx) {
                    segments.push(seg);
                }
                start_idx = None;
            }
            _ => {}
        }
    }

    segments
}

fn contains_variant_keyword(normalized_text: &str) -> bool {
    VARIANT_KEYWORDS
        .iter()
        .any(|kw| contains_whole_phrase(normalized_text, kw))
}

fn contains_whole_phrase(haystack: &str, phrase: &str) -> bool {
    if haystack == phrase {
        return true;
    }

    let mut offset = 0usize;
    while let Some(rel) = haystack.get(offset..).and_then(|s| s.find(phrase)) {
        let start = offset.saturating_add(rel);
        let end = start.saturating_add(phrase.len());

        let left_ok = start == 0
            || haystack
                .get(..start)
                .and_then(|prefix| prefix.chars().next_back())
                .is_some_and(|c| c == ' ');
        let right_ok = end == haystack.len()
            || haystack
                .get(end..)
                .and_then(|suffix| suffix.chars().next())
                .is_some_and(|c| c == ' ');

        if left_ok && right_ok {
            return true;
        }

        offset = start.saturating_add(1);
        if offset >= haystack.len() {
            break;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_unicode_cyrillic_and_punctuation() {
        assert_eq!(normalize_text("Ёлка — Прованс!"), "елка прованс");
        assert_eq!(
            normalize_text("  Kavinsky - Nightcall (2010)  "),
            "kavinsky nightcall 2010"
        );
    }

    #[test]
    fn distinguishes_remixes_and_sped_up_from_neutral_editions() {
        assert!(!is_distinct_variant("Nightcall"));
        assert!(!is_distinct_variant("Nightcall (Remastered 2021)"));
        assert_eq!(
            normalize_dedup_title("Nightcall (Remastered 2021)"),
            "nightcall"
        );

        assert!(is_distinct_variant("Nightcall (Dustin N'Guyen Remix)"));
        assert!(is_distinct_variant("Kerosene (Sped Up)"));
        assert!(is_distinct_variant("Kerosene [Slowed + Reverb]"));
        assert!(is_distinct_variant("Midnight Bootleg"));

        assert_ne!(
            detect_variant_signature("Nightcall (DJ A Remix)"),
            detect_variant_signature("Nightcall (DJ B Remix)")
        );
    }

    #[test]
    fn canonicalizes_isrc() {
        assert_eq!(
            normalize_isrc("ru-a01-26-00001").as_deref(),
            Some("RUA012600001")
        );
        assert_eq!(normalize_isrc("short"), None);
    }
}
