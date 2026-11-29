//! Isolated configuration parameters and client constants for Yandex Music API.
//!
//! Kept in a dedicated module per architecture section 16 so protocol/client updates
//! never require touching business logic.

/// Default Yandex Music API base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.music.yandex.net";

/// Client identification header expected by modern Yandex Music mobile/desktop endpoints.
pub const DEFAULT_CLIENT_HEADER: &str = "YandexMusicAndroid/24023621";

/// Client HMAC-SHA256 signing key for `/get-file-info` lossless/stream resolution.
pub const DEFAULT_FILE_INFO_HMAC_KEY: &str = "p93jhgh689SBReK6ghtw62";

/// Classic MD5 salt used to build signed CDN URLs from `/tracks/{id}/download-info`.
pub const DEFAULT_DOWNLOAD_INFO_SALT: &str = "XGRlBW9FXlekgbPrRHuSiA";

/// Configuration for [`crate::YandexMusicProvider`].
#[derive(Debug, Clone)]
pub struct YandexProviderConfig {
    /// Base API origin without trailing slash (default: `https://api.music.yandex.net`).
    pub base_url: String,
    /// Value for `X-Yandex-Music-Client` header.
    pub client_header: String,
    /// Value for `Accept-Language` header.
    pub accept_language: String,
    /// HMAC-SHA256 key for `/get-file-info` request signing.
    pub file_info_hmac_key: String,
    /// MD5 salt for classic `/download-info` CDN URL signing.
    pub download_info_salt: String,
    /// Whether `flac-mp4` may be requested in `/get-file-info` (verified supported in `symphonia 0.6` `isomp4` + `flac` in Stage A7).
    pub allow_flac_mp4: bool,
    /// Maximum number of track IDs sent in a single `POST /tracks` batch request.
    pub tracks_batch_size: usize,
    /// Default artwork square size substituted for `%%` in Yandex `coverUri` templates.
    pub artwork_size: String,
}

impl Default for YandexProviderConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            client_header: DEFAULT_CLIENT_HEADER.to_owned(),
            accept_language: "ru".to_owned(),
            file_info_hmac_key: DEFAULT_FILE_INFO_HMAC_KEY.to_owned(),
            download_info_salt: DEFAULT_DOWNLOAD_INFO_SALT.to_owned(),
            allow_flac_mp4: true,
            tracks_batch_size: 200,
            artwork_size: "400x400".to_owned(),
        }
    }
}
