//! Sensitive token, header, and URL query redaction for `tracing` logs and error messages.

use std::io::{self, Write};

use dore_domain::{REDACTED_PLACEHOLDER, SecretToken};
use url::Url;

/// Case-insensitive URL query parameter names whose values must always be masked in logs.
const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "oauth_token",
    "access_token",
    "refresh_token",
    "token",
    "sign",
    "signature",
    "secret",
    "api_key",
    "key",
    "policy",
    "key-pair-id",
];

/// Case-insensitive authorization scheme prefixes whose credentials must be masked in text.
const AUTH_SCHEME_PREFIXES: &[&str] =
    &["OAuth ", "oauth ", "Bearer ", "bearer ", "Basic ", "basic "];

/// Produces a log-safe URL string with credentials and sensitive query parameters replaced by `[REDACTED]`.
#[must_use]
pub fn redact_url_str(raw_url: &str, secret: Option<&SecretToken>) -> String {
    let scrubbed_by_url = if let Ok(mut parsed) = Url::parse(raw_url) {
        if !parsed.username().is_empty() {
            let _ = parsed.set_username("REDACTED");
        }
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("REDACTED"));
        }

        let has_query = parsed.query().is_some();
        if has_query {
            let pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .map(|(k, v)| {
                    if is_sensitive_query_key(&k) {
                        (k.into_owned(), REDACTED_PLACEHOLDER.to_owned())
                    } else {
                        (k.into_owned(), v.into_owned())
                    }
                })
                .collect();

            // Write pairs manually so `[REDACTED]` stays readable rather than `%5BREDACTED%5D`.
            let mut rebuilt_query = String::new();
            for (idx, (k, v)) in pairs.iter().enumerate() {
                if idx > 0 {
                    rebuilt_query.push('&');
                }
                rebuilt_query.push_str(k);
                rebuilt_query.push('=');
                rebuilt_query.push_str(v);
            }
            parsed.set_query(Some(&rebuilt_query));
        }

        parsed.into()
    } else {
        redact_query_substrings(raw_url)
    };

    match secret {
        Some(tok) => tok.redact_in_text(&scrubbed_by_url),
        None => scrubbed_by_url,
    }
}

/// Scrubs known auth schemes (`OAuth <token>`, `Bearer <token>`), sensitive query parameters,
/// and any explicit [`SecretToken`] value from arbitrary text or error messages.
#[must_use]
pub fn scrub_sensitive_text(raw: &str, secret: Option<&SecretToken>) -> String {
    let after_secret = match secret {
        Some(tok) => tok.redact_in_text(raw),
        None => raw.to_owned(),
    };
    let after_query = redact_query_substrings(&after_secret);
    redact_auth_schemes(&after_query)
}

fn is_sensitive_query_key(key: &str) -> bool {
    SENSITIVE_QUERY_KEYS
        .iter()
        .any(|candidate| key.eq_ignore_ascii_case(candidate))
}

fn redact_query_substrings(input: &str) -> String {
    let mut current = input.to_owned();
    for key in SENSITIVE_QUERY_KEYS {
        let pattern = format!("{key}=");
        current = mask_value_after_prefix_case_insensitive(
            &current,
            &pattern,
            &['&', ' ', '"', '\'', ')', '>', '\r', '\n', ';'],
        );
    }
    current
}

fn redact_auth_schemes(input: &str) -> String {
    let mut current = input.to_owned();
    for prefix in AUTH_SCHEME_PREFIXES {
        current = mask_value_after_exact_prefix(
            &current,
            prefix,
            &[' ', '"', '\'', ',', ';', ')', '>', '\r', '\n'],
        );
    }
    current
}

fn mask_value_after_exact_prefix(input: &str, prefix: &str, terminators: &[char]) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(pos) = rest.find(prefix) {
        if let Some(before) = rest.get(..pos) {
            out.push_str(before);
        }
        out.push_str(prefix);

        let after_prefix_idx = pos.saturating_add(prefix.len());
        let Some(after_prefix) = rest.get(after_prefix_idx..) else {
            return out;
        };

        let end_idx = after_prefix
            .find(|ch: char| terminators.contains(&ch))
            .unwrap_or(after_prefix.len());

        out.push_str(REDACTED_PLACEHOLDER);
        rest = after_prefix.get(end_idx..).unwrap_or("");
    }

    out.push_str(rest);
    out
}

fn mask_value_after_prefix_case_insensitive(
    input: &str,
    prefix_lower: &str,
    terminators: &[char],
) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains(prefix_lower) {
        return input.to_owned();
    }

    // Only ASCII case-folding is used above; if byte lengths diverge on unusual UTF-8, leave intact
    // unless byte boundaries align cleanly via `.get(...)`.
    if lower.len() != input.len() {
        return input.to_owned();
    }

    let mut out = String::with_capacity(input.len());
    let mut offset = 0usize;

    while let Some(rel_pos) = lower.get(offset..).and_then(|s| s.find(prefix_lower)) {
        let match_start = offset.saturating_add(rel_pos);
        let value_start = match_start.saturating_add(prefix_lower.len());

        let (Some(before_and_key), Some(after_key)) =
            (input.get(offset..value_start), input.get(value_start..))
        else {
            break;
        };

        out.push_str(before_and_key);
        out.push_str(REDACTED_PLACEHOLDER);

        let value_len = after_key
            .find(|ch: char| terminators.contains(&ch))
            .unwrap_or(after_key.len());
        offset = value_start.saturating_add(value_len);
    }

    if let Some(tail) = input.get(offset..) {
        out.push_str(tail);
    }
    out
}

/// Defense-in-depth `std::io::Write` adapter that scrubs auth headers and token query parameters
/// before forwarding formatted `tracing` log lines to an underlying writer.
#[derive(Debug, Clone)]
pub struct RedactingWriter<W> {
    inner: W,
}

impl<W> RedactingWriter<W> {
    /// Wraps an `io::Write` sink in a [`RedactingWriter`].
    #[must_use]
    pub const fn new(inner: W) -> Self {
        Self { inner }
    }

    /// Consumes the wrapper and returns the inner writer.
    #[must_use]
    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        let scrubbed = scrub_sensitive_text(&text, None);
        self.inner.write_all(scrubbed.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_sensitive_query_params_and_preserves_safe_params() {
        let raw = "https://api.music.yandex.net/get-file-info?trackId=123&sign=deadbeef999&oauth_token=y0_secret&codecs=flac";
        let safe = redact_url_str(raw, None);

        assert!(!safe.contains("deadbeef999"));
        assert!(!safe.contains("y0_secret"));
        assert!(safe.contains("trackId=123"));
        assert!(safe.contains("codecs=flac"));
        assert!(safe.contains("sign=[REDACTED]"));
        assert!(safe.contains("oauth_token=[REDACTED]"));
    }

    #[test]
    fn scrubs_oauth_and_bearer_headers_and_explicit_secret_token() {
        let secret = SecretToken::new("y0_AgAAAAB_MySecretToken").unwrap();
        let line =
            "Header Authorization: OAuth y0_AgAAAAB_MySecretToken, fallback Bearer xyz987654";
        let scrubbed = scrub_sensitive_text(line, Some(&secret));

        assert!(!scrubbed.contains("y0_AgAAAAB_MySecretToken"));
        assert!(!scrubbed.contains("xyz987654"));
        assert!(scrubbed.contains("OAuth [REDACTED]"));
        assert!(scrubbed.contains("Bearer [REDACTED]"));
    }

    #[test]
    fn redacting_writer_scrubs_formatted_log_bytes() {
        let mut sink = Vec::new();
        {
            let mut writer = RedactingWriter::new(&mut sink);
            write!(
                writer,
                "WARN request failed url=https://example.test/api?access_token=topsecret123 auth=OAuth rawtok999"
            )
            .unwrap();
        }
        let written = String::from_utf8(sink).unwrap();
        assert!(!written.contains("topsecret123"));
        assert!(!written.contains("rawtok999"));
        assert!(written.contains("access_token=[REDACTED]"));
        assert!(written.contains("OAuth [REDACTED]"));
    }
}
