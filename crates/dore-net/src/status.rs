//! Translation of HTTP status codes, `Retry-After` headers, and transport errors into [`ProviderError`].

use std::time::{Duration, SystemTime};

use dore_domain::{ProviderError, SecretToken, UnavailableReason};
use http::{HeaderMap, StatusCode, header::RETRY_AFTER};

use crate::redact::scrub_sensitive_text;

/// Maximum number of characters kept from an error response body snippet.
const MAX_ERROR_BODY_CHARS: usize = 160;

/// Parses an HTTP `Retry-After` header (RFC 9110 §10.2.3) as either delta-seconds or an HTTP-date.
#[must_use]
pub fn parse_retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }

    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }

    if let Ok(target_time) = httpdate::parse_http_date(raw) {
        return Some(target_time.duration_since(now).unwrap_or(Duration::ZERO));
    }

    None
}

/// Maps a non-2xx HTTP status code and response headers/body snippet into a typed [`ProviderError`].
#[must_use]
pub fn map_http_status(
    status: StatusCode,
    headers: &HeaderMap,
    body_snippet: &str,
    secret: Option<&SecretToken>,
) -> ProviderError {
    match status {
        StatusCode::UNAUTHORIZED => ProviderError::Unauthorized,
        StatusCode::FORBIDDEN | StatusCode::GONE => ProviderError::StreamExpired,
        StatusCode::NOT_FOUND => ProviderError::NotFound,
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => ProviderError::Timeout,
        StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED => ProviderError::RevisionConflict {
            server_revision: None,
        },
        StatusCode::TOO_MANY_REQUESTS => ProviderError::RateLimited {
            retry_after: parse_retry_after(headers, SystemTime::now()),
        },
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS => {
            ProviderError::Unavailable(UnavailableReason::Region)
        }
        other => {
            let sanitized = sanitize_body_snippet(body_snippet, other, secret);
            ProviderError::ServerError {
                status: other.as_u16(),
                message: sanitized,
            }
        }
    }
}

/// Maps a `reqwest::Error` into a sanitized [`ProviderError`] without leaking URLs or tokens.
#[must_use]
pub fn map_reqwest_error(err: &reqwest::Error, secret: Option<&SecretToken>) -> ProviderError {
    if err.is_timeout() {
        return ProviderError::Timeout;
    }

    // Strip embedded URL (` for url (...)`) when building display text, and scrub any residual text.
    let raw_msg = strip_reqwest_url(&err.to_string());
    let scrubbed = scrub_sensitive_text(&raw_msg, secret);
    ProviderError::Network(scrubbed)
}

fn strip_reqwest_url(raw: &str) -> String {
    if let Some((prefix, rest)) = raw.split_once(" for url (") {
        if let Some(close_idx) = rest.find(')') {
            let suffix = rest.get(close_idx.saturating_add(1)..).unwrap_or("");
            return format!("{prefix}{suffix}");
        }
        return prefix.to_owned();
    }
    raw.to_owned()
}

fn sanitize_body_snippet(
    body_snippet: &str,
    status: StatusCode,
    secret: Option<&SecretToken>,
) -> String {
    let trimmed = body_snippet.trim();
    if trimmed.is_empty() {
        return status.canonical_reason().unwrap_or("HTTP error").to_owned();
    }

    let truncated: String = trimmed.chars().take(MAX_ERROR_BODY_CHARS).collect();
    scrub_sensitive_text(&truncated, secret)
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    #[test]
    fn maps_core_http_status_codes_to_provider_errors() {
        let empty = HeaderMap::new();

        assert_eq!(
            map_http_status(StatusCode::UNAUTHORIZED, &empty, "", None),
            ProviderError::Unauthorized
        );
        assert_eq!(
            map_http_status(StatusCode::FORBIDDEN, &empty, "", None),
            ProviderError::StreamExpired
        );
        assert_eq!(
            map_http_status(StatusCode::GONE, &empty, "", None),
            ProviderError::StreamExpired
        );
        assert_eq!(
            map_http_status(StatusCode::NOT_FOUND, &empty, "", None),
            ProviderError::NotFound
        );
        assert_eq!(
            map_http_status(StatusCode::CONFLICT, &empty, "", None),
            ProviderError::RevisionConflict {
                server_revision: None
            }
        );
        assert_eq!(
            map_http_status(StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS, &empty, "", None),
            ProviderError::Unavailable(UnavailableReason::Region)
        );

        let server_err = map_http_status(
            StatusCode::BAD_GATEWAY,
            &empty,
            "upstream unavailable",
            None,
        );
        assert_eq!(
            server_err,
            ProviderError::ServerError {
                status: 502,
                message: "upstream unavailable".to_owned(),
            }
        );
    }

    #[test]
    fn parses_retry_after_seconds_and_http_date() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("7"));
        assert_eq!(
            parse_retry_after(&headers, SystemTime::now()),
            Some(Duration::from_secs(7))
        );

        let base = httpdate::parse_http_date("Mon, 30 Nov 2026 12:00:00 GMT").unwrap();
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Mon, 30 Nov 2026 12:00:12 GMT"),
        );
        assert_eq!(
            parse_retry_after(&headers, base),
            Some(Duration::from_secs(12))
        );
    }

    #[test]
    fn strips_reqwest_for_url_suffix_preserving_message() {
        let raw = "error sending request for url (https://cf-hls-media.sndcdn.com/playlist/123.m3u8?Policy=eyJ&Signature=abc&Key-Pair-Id=K123)";
        assert_eq!(strip_reqwest_url(raw), "error sending request");

        let with_suffix =
            "error decoding response body for url (https://example.com/a?b=1): unexpected EOF";
        assert_eq!(
            strip_reqwest_url(with_suffix),
            "error decoding response body: unexpected EOF"
        );
    }
}
