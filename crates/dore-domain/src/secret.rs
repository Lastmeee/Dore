//! Secret credential wrapper with guaranteed log/display redaction.

use std::fmt;

/// Placeholder string substituted whenever a secret is formatted or scrubbed.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Validation errors when constructing a [`SecretToken`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecretTokenError {
    /// Token string is empty or contains only whitespace.
    #[error("токен не может быть пустым")]
    Empty,

    /// Token contains ASCII control characters (such as CR/LF header-injection characters).
    #[error("токен содержит недопустимые управляющие символы")]
    InvalidCharacters,
}

/// OAuth / API access token wrapper that never leaks its secret value in `Debug` or `Display`.
///
/// Intentionally does **not** implement `serde::Serialize`, preventing accidental persistence
/// into JSON config files or SQLite columns (tokens belong exclusively in OS keyring / memory).
#[derive(Clone, PartialEq, Eq)]
pub struct SecretToken {
    inner: String,
}

impl SecretToken {
    /// Creates a new [`SecretToken`] after trimming surrounding whitespace and validating characters.
    pub fn new(raw: impl Into<String>) -> Result<Self, SecretTokenError> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(SecretTokenError::Empty);
        }
        if trimmed.chars().any(char::is_control) {
            return Err(SecretTokenError::InvalidCharacters);
        }
        Ok(Self {
            inner: trimmed.to_owned(),
        })
    }

    /// Explicitly exposes the raw token string for HTTP `Authorization` headers or OS keyring storage.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.inner
    }

    /// Replaces any occurrence of this raw secret inside `text` with `[REDACTED]`.
    ///
    /// Useful when scrubbing transport error messages or URLs before logging.
    #[must_use]
    pub fn redact_in_text(&self, text: &str) -> String {
        if self.inner.is_empty() || !text.contains(&self.inner) {
            return text.to_owned();
        }
        text.replace(&self.inner, REDACTED_PLACEHOLDER)
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken([REDACTED])")
    }
}

impl fmt::Display for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED_PLACEHOLDER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_secret_in_debug_and_display() {
        let raw_secret = "y0_AgAAAAABcDeFgHiJkLmNoPqRsTuVwXyZ_999";
        let token = SecretToken::new(raw_secret).unwrap();

        let debug_out = format!("{token:?}");
        let display_out = format!("{token}");

        assert_eq!(debug_out, "SecretToken([REDACTED])");
        assert_eq!(display_out, "[REDACTED]");
        assert!(!debug_out.contains(raw_secret));
        assert!(!display_out.contains(raw_secret));
        assert_eq!(token.expose_secret(), raw_secret);
    }

    #[test]
    fn trims_surrounding_whitespace_and_rejects_invalid_tokens() {
        let token = SecretToken::new("  my_valid_token_123 \n ").unwrap();
        assert_eq!(token.expose_secret(), "my_valid_token_123");

        assert_eq!(SecretToken::new(""), Err(SecretTokenError::Empty));
        assert_eq!(SecretToken::new("   \t\n "), Err(SecretTokenError::Empty));
        assert_eq!(
            SecretToken::new("bad\r\nheader-injection"),
            Err(SecretTokenError::InvalidCharacters)
        );
    }

    #[test]
    fn redacts_secret_occurrences_inside_arbitrary_log_messages() {
        let token = SecretToken::new("super_secret_oauth_val").unwrap();
        let raw_msg = "GET https://api.example/me?oauth_token=super_secret_oauth_val failed";
        let scrubbed = token.redact_in_text(raw_msg);

        assert!(!scrubbed.contains("super_secret_oauth_val"));
        assert_eq!(
            scrubbed,
            "GET https://api.example/me?oauth_token=[REDACTED] failed"
        );
    }
}
