//! Unified provider error hierarchy and track unavailability reasons.

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Reason why a track cannot be played in full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    /// Geo-blocked in the user's region.
    Region,
    /// Requires an active subscription (e.g. Yandex Plus).
    SubscriptionRequired,
    /// Encrypted with unsupported DRM (e.g. SoundCloud Go+ encrypted HLS).
    DrmProtected,
    /// Only a short preview snippet (e.g. 30 s) is served by the provider.
    PreviewOnly,
    /// Track was deleted or hidden by the rightsholder/uploader.
    Removed,
}

impl UnavailableReason {
    /// Short database/code slug matching architecture section 13 (`preview | drm | region | removed | subscription`).
    #[must_use]
    pub const fn as_slug(self) -> &'static str {
        match self {
            Self::Region => "region",
            Self::SubscriptionRequired => "subscription",
            Self::DrmProtected => "drm",
            Self::PreviewOnly => "preview",
            Self::Removed => "removed",
        }
    }
}

impl fmt::Display for UnavailableReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Region => "недоступен в вашем регионе",
            Self::SubscriptionRequired => "требуется подписка",
            Self::DrmProtected => "защищён DRM",
            Self::PreviewOnly => "доступно только превью",
            Self::Removed => "удалён правообладателем",
        };
        f.write_str(text)
    }
}

/// Unified provider error used by `dore-net` and `dore-core` to decide retries,
/// stream re-resolution, auth prompts, and circuit-breaker state transitions.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    /// Network connectivity or connection reset failure.
    #[error("сеть недоступна: {0}")]
    Network(String),

    /// Connect or request timeout elapsed.
    #[error("таймаут запроса")]
    Timeout,

    /// Upstream server returned a 5xx or unexpected transient HTTP error.
    #[error("ошибка сервера ({status}): {message}")]
    ServerError {
        /// HTTP status code (typically 500..=599).
        status: u16,
        /// Sanitized status or body summary.
        message: String,
    },

    /// Token is missing, invalid, or expired (`401`).
    #[error("требуется вход")]
    Unauthorized,

    /// Signed media stream URL expired or returned `403` / `410`.
    #[error("ссылка на поток истекла или запрещена")]
    StreamExpired,

    /// Requested track, playlist, or resource does not exist (`404`).
    #[error("ресурс не найден")]
    NotFound,

    /// Provider rate limit hit (`429`), with optional `Retry-After` delay.
    #[error("слишком много запросов")]
    RateLimited {
        /// Server-instructed backoff duration from `Retry-After`, if present.
        retry_after: Option<Duration>,
    },

    /// Track exists in catalog but is restricted or unplayable.
    #[error("трек недоступен: {0}")]
    Unavailable(UnavailableReason),

    /// Cloud playlist modification conflicted with a newer server revision.
    #[error("конфликт ревизии плейлиста")]
    RevisionConflict {
        /// Latest known revision reported by the server, if available.
        server_revision: Option<u64>,
    },

    /// Upstream response JSON/payload could not be parsed despite tolerant DTOs.
    #[error("формат API изменился: {0}")]
    ApiChanged(String),

    /// Provider circuit breaker is currently open after repeated failures.
    #[error("провайдер временно отключён")]
    CircuitOpen,
}

impl ProviderError {
    /// Returns `true` if an idempotent request failing with this error may be retried.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::Network(_) | Self::Timeout | Self::RateLimited { .. } => true,
            Self::ServerError { status, .. } => *status >= 500,
            Self::Unauthorized
            | Self::StreamExpired
            | Self::NotFound
            | Self::Unavailable(_)
            | Self::RevisionConflict { .. }
            | Self::ApiChanged(_)
            | Self::CircuitOpen => false,
        }
    }

    /// Returns `true` if this error indicates provider-wide degradation and should
    /// increment the provider's circuit-breaker failure counter.
    #[must_use]
    pub const fn counts_toward_circuit_breaker(&self) -> bool {
        match self {
            Self::Network(_) | Self::Timeout | Self::RateLimited { .. } | Self::ApiChanged(_) => {
                true
            }
            Self::ServerError { status, .. } => *status >= 500,
            Self::Unauthorized
            | Self::StreamExpired
            | Self::NotFound
            | Self::Unavailable(_)
            | Self::RevisionConflict { .. }
            | Self::CircuitOpen => false,
        }
    }

    /// Returns `true` when the user must re-authenticate (`401`).
    #[must_use]
    pub const fn is_auth_error(&self) -> bool {
        matches!(self, Self::Unauthorized)
    }

    /// Returns `true` when a media stream URL must be re-resolved (`403`/`410`).
    #[must_use]
    pub const fn is_stream_expired(&self) -> bool {
        matches!(self, Self::StreamExpired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_retryable_and_circuit_breaker_errors_accurately() {
        assert!(ProviderError::Timeout.is_retryable());
        assert!(ProviderError::Network("connection reset".into()).is_retryable());
        assert!(
            ProviderError::RateLimited {
                retry_after: Some(Duration::from_secs(3)),
            }
            .is_retryable()
        );
        assert!(
            ProviderError::ServerError {
                status: 503,
                message: "Service Unavailable".into(),
            }
            .is_retryable()
        );

        assert!(!ProviderError::Unauthorized.is_retryable());
        assert!(!ProviderError::NotFound.is_retryable());
        assert!(!ProviderError::StreamExpired.is_retryable());
        assert!(!ProviderError::Unavailable(UnavailableReason::DrmProtected).is_retryable());
        assert!(
            !ProviderError::RevisionConflict {
                server_revision: Some(42),
            }
            .is_retryable()
        );

        // Domain-level track/auth outcomes must not trip the circuit breaker
        assert!(!ProviderError::NotFound.counts_toward_circuit_breaker());
        assert!(!ProviderError::Unauthorized.counts_toward_circuit_breaker());
        assert!(
            !ProviderError::Unavailable(UnavailableReason::Region).counts_toward_circuit_breaker()
        );
        assert!(
            ProviderError::ApiChanged("missing result field".into())
                .counts_toward_circuit_breaker()
        );
    }
}
