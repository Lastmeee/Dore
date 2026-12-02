#![forbid(unsafe_code)]
//! Yandex Music provider implementation: auth, search, signed file info, Rotor wave, and cloud library.

pub mod config;
pub mod crypto;
pub mod dto;
pub mod provider;

pub use config::{
    DEFAULT_BASE_URL, DEFAULT_CLIENT_HEADER, DEFAULT_DOWNLOAD_INFO_SALT,
    DEFAULT_FILE_INFO_HMAC_KEY, YandexProviderConfig,
};
pub use crypto::{
    ENCRAW_DEFAULT_IV, build_direct_download_url, decode_encraw_key_hex,
    decrypt_aes128_ctr_at_offset, sign_get_file_info,
};
pub use dto::normalize_yandex_image_uri;
pub use provider::{YandexMusicProvider, YandexPlaylistUrl, parse_yandex_playlist_url};
