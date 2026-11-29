//! Isolated SoundCloud configuration constants and tuning parameters.

use std::time::Duration;

/// Default SoundCloud public web origin (used to discover JS asset bundles and `client_id`).
pub const DEFAULT_WEB_BASE_URL: &str = "https://soundcloud.com";

/// Default SoundCloud API v2 base URL.
pub const DEFAULT_API_BASE_URL: &str = "https://api-v2.soundcloud.com";

/// Configuration for [`crate::SoundCloudProvider`].
#[derive(Debug, Clone)]
pub struct SoundCloudProviderConfig {
    /// Web origin scraped when extracting a fresh `client_id` (default: `https://soundcloud.com`).
    pub web_base_url: String,
    /// API v2 origin (default: `https://api-v2.soundcloud.com`).
    pub api_base_url: String,
    /// Minimum interval between live `client_id` scrapes on `401`/`403` (architecture section 7.2: `10 min`).
    pub min_client_id_refresh_interval: Duration,
    /// Maximum number of `<script src="...">` bundles inspected (from the end of HTML backwards).
    pub max_script_bundles_to_scan: usize,
    /// Maximum number of IDs passed to `GET /tracks?ids=...` per batch.
    pub tracks_batch_size: usize,
}

impl Default for SoundCloudProviderConfig {
    fn default() -> Self {
        Self {
            web_base_url: DEFAULT_WEB_BASE_URL.to_owned(),
            api_base_url: DEFAULT_API_BASE_URL.to_owned(),
            min_client_id_refresh_interval: Duration::from_secs(10 * 60),
            max_script_bundles_to_scan: 6,
            tracks_batch_size: 50,
        }
    }
}
