//! Universal track URI (`dore://<provider>/<native_id>`) and provider identifiers.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Canonical URI scheme prefix for all Dore tracks.
pub const DORE_URI_SCHEME: &str = "dore://";

/// Supported music source providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// Yandex Music (`yandex`).
    Yandex,
    /// SoundCloud (`soundcloud`).
    SoundCloud,
    /// Local audio file on disk (`local`).
    Local,
}

impl ProviderKind {
    /// Returns the canonical lowercase identifier used in URIs and SQLite columns.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Yandex => "yandex",
            Self::SoundCloud => "soundcloud",
            Self::Local => "local",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors produced when parsing a [`ProviderKind`] or [`TrackUri`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrackUriError {
    /// URI does not start with `dore://`.
    #[error("URI трека должен начинаться с '{DORE_URI_SCHEME}'")]
    MissingScheme,

    /// Provider segment or `/` separator is missing.
    #[error("в URI трека отсутствует разделитель провайдера и идентификатора")]
    MissingSeparator,

    /// Provider name is not recognized.
    #[error("неизвестный провайдер '{0}'")]
    UnknownProvider(String),

    /// Track native identifier is empty.
    #[error("пустой идентификатор трека")]
    EmptyNativeId,

    /// Track native identifier contains disallowed characters (whitespace, control chars, `?`, `#`, or leading/trailing `/`).
    #[error("недопустимый идентификатор трека '{0}'")]
    InvalidNativeId(String),
}

impl FromStr for ProviderKind {
    type Err = TrackUriError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "yandex" => Ok(Self::Yandex),
            "soundcloud" => Ok(Self::SoundCloud),
            "local" => Ok(Self::Local),
            other => Err(TrackUriError::UnknownProvider(other.to_owned())),
        }
    }
}

/// Universal lazy-resolved track identifier (`dore://yandex/12345`, `dore://soundcloud/98765`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrackUri {
    provider: ProviderKind,
    native_id: String,
}

impl TrackUri {
    /// Creates a validated [`TrackUri`] from a provider and native provider ID.
    pub fn new(
        provider: ProviderKind,
        native_id: impl Into<String>,
    ) -> Result<Self, TrackUriError> {
        let native_id = native_id.into();
        validate_native_id(&native_id)?;
        Ok(Self {
            provider,
            native_id,
        })
    }

    /// Shorthand constructor for a Yandex Music track URI (`dore://yandex/<native_id>`).
    pub fn yandex(native_id: impl Into<String>) -> Result<Self, TrackUriError> {
        Self::new(ProviderKind::Yandex, native_id)
    }

    /// Shorthand constructor for a SoundCloud track URI (`dore://soundcloud/<native_id>`).
    pub fn soundcloud(native_id: impl Into<String>) -> Result<Self, TrackUriError> {
        Self::new(ProviderKind::SoundCloud, native_id)
    }

    /// Shorthand constructor for a local file track URI (`dore://local/<native_id>`).
    pub fn local(native_id: impl Into<String>) -> Result<Self, TrackUriError> {
        Self::new(ProviderKind::Local, native_id)
    }

    /// Source provider of this track.
    #[must_use]
    pub const fn provider(&self) -> ProviderKind {
        self.provider
    }

    /// Provider-native identifier (e.g. `"12345"` or `"12345:6789"`).
    #[must_use]
    pub fn native_id(&self) -> &str {
        &self.native_id
    }
}

fn validate_native_id(native_id: &str) -> Result<(), TrackUriError> {
    if native_id.is_empty() {
        return Err(TrackUriError::EmptyNativeId);
    }

    if native_id.starts_with('/')
        || native_id.ends_with('/')
        || native_id.contains("//")
        || native_id
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '?' | '#' | '\\'))
    {
        return Err(TrackUriError::InvalidNativeId(native_id.to_owned()));
    }

    Ok(())
}

impl fmt::Display for TrackUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{DORE_URI_SCHEME}{}/{}", self.provider, self.native_id)
    }
}

impl FromStr for TrackUri {
    type Err = TrackUriError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let remainder = raw
            .strip_prefix(DORE_URI_SCHEME)
            .ok_or(TrackUriError::MissingScheme)?;

        let (provider_raw, native_id) = remainder
            .split_once('/')
            .ok_or(TrackUriError::MissingSeparator)?;

        let provider = ProviderKind::from_str(provider_raw)?;
        Self::new(provider, native_id)
    }
}

impl Serialize for TrackUri {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TrackUri {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(de::Error::custom)
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_yandex_uri() {
        let uri: TrackUri = "dore://yandex/43127890".parse().unwrap();
        assert_eq!(uri.provider(), ProviderKind::Yandex);
        assert_eq!(uri.native_id(), "43127890");
        assert_eq!(uri.to_string(), "dore://yandex/43127890");
    }

    #[test]
    fn parses_album_qualified_yandex_uri_and_soundcloud_uri() {
        let ym = TrackUri::yandex("123456:98765").unwrap();
        assert_eq!(ym.to_string(), "dore://yandex/123456:98765");
        assert_eq!(
            ym,
            "dore://yandex/123456:98765".parse::<TrackUri>().unwrap()
        );

        let sc = TrackUri::soundcloud("198273645").unwrap();
        assert_eq!(sc.provider(), ProviderKind::SoundCloud);
        assert_eq!(sc.native_id(), "198273645");
        assert_eq!(sc.to_string(), "dore://soundcloud/198273645");
    }

    #[test]
    fn serde_roundtrip_uses_compact_string_representation() {
        let uri = TrackUri::yandex("777").unwrap();
        let json = serde_json::to_string(&uri).unwrap();
        assert_eq!(json, "\"dore://yandex/777\"");

        let decoded: TrackUri = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, uri);
    }

    #[test]
    fn rejects_malformed_uris() {
        assert_eq!(
            "https://yandex.ru/123".parse::<TrackUri>(),
            Err(TrackUriError::MissingScheme)
        );
        assert_eq!(
            "dore://yandex".parse::<TrackUri>(),
            Err(TrackUriError::MissingSeparator)
        );
        assert_eq!(
            "dore://spotify/123".parse::<TrackUri>(),
            Err(TrackUriError::UnknownProvider("spotify".to_owned()))
        );
        assert_eq!(
            "dore://yandex/".parse::<TrackUri>(),
            Err(TrackUriError::EmptyNativeId)
        );
        assert!(matches!(
            "dore://yandex/123 456".parse::<TrackUri>(),
            Err(TrackUriError::InvalidNativeId(_))
        ));
        assert!(matches!(
            "dore://yandex//123".parse::<TrackUri>(),
            Err(TrackUriError::InvalidNativeId(_))
        ));
        assert!(matches!(
            "dore://soundcloud/123?secret=1".parse::<TrackUri>(),
            Err(TrackUriError::InvalidNativeId(_))
        ));
        assert!(matches!(
            "dore://soundcloud/123#frag".parse::<TrackUri>(),
            Err(TrackUriError::InvalidNativeId(_))
        ));
    }

    #[test]
    fn provider_kind_serde_matches_db_schema_names() {
        assert_eq!(
            serde_json::to_string(&ProviderKind::Yandex).unwrap(),
            "\"yandex\""
        );
        assert_eq!(
            serde_json::to_string(&ProviderKind::SoundCloud).unwrap(),
            "\"soundcloud\""
        );
    }
}
