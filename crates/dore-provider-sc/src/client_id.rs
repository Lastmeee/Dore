//! Public `client_id` extraction from SoundCloud web scripts and rate-limited refresh on `401`/`403`.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use dore_domain::{ProviderError, ProviderKind};
use dore_net::{NetClient, NetRequest};
use regex::Regex;
use tokio::sync::Mutex;
use url::Url;

fn script_src_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"<script[^>]+src=["']([^"']+\.js(?:\?[^"']*)?)["']"#).ok())
        .as_ref()
}

fn client_id_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"client_id\s*[:=]\s*["']?([A-Za-z0-9]{32})["']?"#).ok())
        .as_ref()
}

/// Extracts `<script src="...js">` asset URLs from SoundCloud's HTML landing page,
/// resolving relative paths against `base_url`.
#[must_use]
pub fn extract_script_urls(html: &str, base_url: &str) -> Vec<String> {
    let Some(re) = script_src_regex() else {
        return Vec::new();
    };
    let parsed_base = Url::parse(base_url).ok();
    let mut urls = Vec::new();

    for caps in re.captures_iter(html) {
        let Some(raw_src) = caps.get(1).map(|m| m.as_str().trim()) else {
            continue;
        };
        if raw_src.is_empty() {
            continue;
        }

        let resolved = if raw_src.starts_with("https://") || raw_src.starts_with("http://") {
            Some(raw_src.to_owned())
        } else {
            parsed_base
                .as_ref()
                .and_then(|base| base.join(raw_src).ok())
                .map(Into::into)
        };

        if let Some(full_url) = resolved
            && !urls.contains(&full_url)
        {
            urls.push(full_url);
        }
    }

    urls
}

/// Extracts a 32-character alphanumeric SoundCloud `client_id` from a JavaScript bundle.
#[must_use]
pub fn extract_client_id_from_script(js_source: &str) -> Option<String> {
    client_id_regex()?
        .captures(js_source)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_owned())
}

#[derive(Debug, Default)]
struct ClientIdState {
    client_id: Option<String>,
    last_scraped_at: Option<Instant>,
}

/// Thread-safe, single-flight manager for SoundCloud's public `client_id`.
///
/// Enforces architecture section 7.2:
/// - Reuses cached/persisted `client_id` across requests.
/// - Re-scrapes only on `401`/`403`, throttled to at most once per `min_refresh_interval` (`10 min`).
#[derive(Debug, Clone)]
pub struct ClientIdManager {
    web_base_url: String,
    min_refresh_interval: Duration,
    max_bundles: usize,
    state: Arc<Mutex<ClientIdState>>,
}

impl ClientIdManager {
    /// Creates a new [`ClientIdManager`] with an optional pre-cached `seed_client_id` (e.g. from SQLite).
    #[must_use]
    pub fn new(
        web_base_url: String,
        min_refresh_interval: Duration,
        max_bundles: usize,
        seed_client_id: Option<String>,
    ) -> Self {
        let cleaned_seed = seed_client_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Self {
            web_base_url,
            min_refresh_interval,
            max_bundles: max_bundles.max(1),
            state: Arc::new(Mutex::new(ClientIdState {
                client_id: cleaned_seed,
                last_scraped_at: None,
            })),
        }
    }

    /// Returns the currently cached `client_id` without performing network I/O.
    pub async fn cached(&self) -> Option<String> {
        self.state.lock().await.client_id.clone()
    }

    /// Clears the cached `client_id` and refresh cooldown so the next request scrapes a fresh ID
    /// (used when the user explicitly clicks Retry after SoundCloud degradation).
    pub async fn invalidate(&self) {
        let mut guard = self.state.lock().await;
        guard.client_id = None;
        guard.last_scraped_at = None;
    }

    /// Returns the cached `client_id`, or scrapes it from `web_base_url` if none is cached yet.
    pub async fn get_or_fetch(&self, net: &NetClient) -> Result<String, ProviderError> {
        let mut guard = self.state.lock().await;
        if let Some(existing) = &guard.client_id {
            return Ok(existing.clone());
        }

        let fresh = self.scrape_fresh_client_id(net).await?;
        guard.client_id = Some(fresh.clone());
        guard.last_scraped_at = Some(Instant::now());
        Ok(fresh)
    }

    /// Refreshes `client_id` after a `401`/`403` response for `failed_client_id`,
    /// respecting `min_refresh_interval` between live scrapes.
    pub async fn refresh_after_auth_error(
        &self,
        net: &NetClient,
        failed_client_id: &str,
    ) -> Result<String, ProviderError> {
        let mut guard = self.state.lock().await;

        // If a concurrent request already rotated `client_id`, reuse the newer value immediately.
        if let Some(current) = &guard.client_id
            && current != failed_client_id
        {
            return Ok(current.clone());
        }

        if let Some(last_scrape) = guard.last_scraped_at
            && last_scrape.elapsed() < self.min_refresh_interval
        {
            tracing::warn!(
                cooldown_secs = self.min_refresh_interval.as_secs(),
                "SoundCloud client_id rejected, but refresh cooldown has not elapsed yet"
            );
            return Err(ProviderError::Unauthorized);
        }

        tracing::info!("scraping fresh SoundCloud client_id after 401/403");
        let fresh = self.scrape_fresh_client_id(net).await?;
        guard.client_id = Some(fresh.clone());
        guard.last_scraped_at = Some(Instant::now());
        Ok(fresh)
    }

    async fn scrape_fresh_client_id(&self, net: &NetClient) -> Result<String, ProviderError> {
        let html_resp = net
            .send_bytes(
                NetRequest::get(ProviderKind::SoundCloud, &self.web_base_url)
                    .defer_circuit_success(),
            )
            .await?;
        let html = String::from_utf8_lossy(&html_resp.body);

        // Sometimes inline config scripts contain `client_id` directly
        if let Some(inline_id) = extract_client_id_from_script(&html) {
            net.record_provider_success(ProviderKind::SoundCloud);
            return Ok(inline_id);
        }

        let script_urls = extract_script_urls(&html, &self.web_base_url);
        if script_urls.is_empty() {
            let err = ProviderError::ApiChanged(
                "не найдены ссылки на JS-скрипты на странице SoundCloud".to_owned(),
            );
            net.record_provider_failure(ProviderKind::SoundCloud, &err);
            return Err(err);
        }

        // SoundCloud places its main application config in the last asset bundles
        for script_url in script_urls.iter().rev().take(self.max_bundles) {
            match net
                .send_bytes(
                    NetRequest::get(ProviderKind::SoundCloud, script_url).defer_circuit_success(),
                )
                .await
            {
                Ok(js_resp) => {
                    let js_text = String::from_utf8_lossy(&js_resp.body);
                    if let Some(found) = extract_client_id_from_script(&js_text) {
                        tracing::info!(
                            "successfully extracted SoundCloud client_id from JS bundle"
                        );
                        net.record_provider_success(ProviderKind::SoundCloud);
                        return Ok(found);
                    }
                }
                Err(err) => {
                    tracing::debug!(
                        script_url,
                        error = %err,
                        "failed to fetch SoundCloud script bundle while searching for client_id"
                    );
                }
            }
        }

        let err = ProviderError::ApiChanged(
            "не удалось найти client_id в скриптах SoundCloud".to_owned(),
        );
        net.record_provider_failure(ProviderKind::SoundCloud, &err);
        Err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_script_urls_and_32_char_client_id() {
        let html = r#"
            <html>
              <body>
                <script crossorigin src="https://a-v2.sndcdn.com/assets/0-vendor.js"></script>
                <script src="/assets/49-app-bundle.js"></script>
              </body>
            </html>
        "#;

        let urls = extract_script_urls(html, "https://soundcloud.com");
        assert_eq!(
            urls,
            vec![
                "https://a-v2.sndcdn.com/assets/0-vendor.js".to_owned(),
                "https://soundcloud.com/assets/49-app-bundle.js".to_owned(),
            ]
        );

        let js = r#"window.__sc_hydration=[];var cfg={env:"prod",client_id:"a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6",api_v2:true};"#;
        assert_eq!(
            extract_client_id_from_script(js).as_deref(),
            Some("a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6")
        );
    }
}
