#![forbid(unsafe_code)]
//! SoundCloud provider implementation: `client_id` extraction, metadata cleaning,
//! HLS `#EXT-X-MAP` manifest parsing, and transcoding selection.

pub mod client_id;
pub mod config;
pub mod dto;
pub mod hls;
pub mod metadata;
pub mod provider;

pub use client_id::{ClientIdManager, extract_client_id_from_script, extract_script_urls};
pub use config::{DEFAULT_API_BASE_URL, DEFAULT_WEB_BASE_URL, SoundCloudProviderConfig};
pub use dto::{SelectedTranscoding, TranscodingTier};
pub use hls::{
    ByteRangeSpec, HlsInitMap, HlsSegmentSpec, ParsedHlsManifest, parse_hls_media_playlist,
};
pub use metadata::{CleanedScMetadata, clean_soundcloud_metadata, upgrade_soundcloud_artwork_url};
pub use provider::{SoundCloudProvider, parse_soundcloud_playlist_url};
