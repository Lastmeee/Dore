//! SoundCloud `MusicProvider` implementation with automatic `client_id` rotation,
//! metadata normalization, HLS `#EXT-X-MAP` inspection, and transcoding selection.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::Utc;
use dore_domain::{
    MusicProvider, ProviderError, ProviderKind, QualityPreference, ResolvedStream, StreamSource,
    UnifiedTrack,
};
use dore_net::{NetClient, NetRequest, NetResponse};
use serde::de::DeserializeOwned;

use crate::client_id::ClientIdManager;
use crate::config::SoundCloudProviderConfig;
use crate::dto::{ScSearchResponseDto, ScStreamUrlDto, ScTrackDto, rank_supported_transcodings};
use crate::hls::{ParsedHlsManifest, parse_hls_media_playlist};

/// SoundCloud catalog & stream provider (no user login; local-first library in Dore).
#[derive(Debug, Clone)]
pub struct SoundCloudProvider {
    net: NetClient,
    config: SoundCloudProviderConfig,
    client_ids: ClientIdManager,
}

impl SoundCloudProvider {
    /// Creates a [`SoundCloudProvider`] that scrapes `client_id` lazily on first use.
    #[must_use]
    pub fn new(net: NetClient, config: SoundCloudProviderConfig) -> Self {
        Self::with_cached_client_id(net, config, None)
    }

    /// Creates a [`SoundCloudProvider`] initialized with a previously persisted `client_id`
    /// (e.g. from SQLite `PROVIDER_STATE.sc_client_id`).
    #[must_use]
    pub fn with_cached_client_id(
        net: NetClient,
        config: SoundCloudProviderConfig,
        seed_client_id: Option<String>,
    ) -> Self {
        let client_ids = ClientIdManager::new(
            config.web_base_url.clone(),
            config.min_client_id_refresh_interval,
            config.max_script_bundles_to_scan,
            seed_client_id,
        );
        Self {
            net,
            config,
            client_ids,
        }
    }

    /// Returns the currently cached `client_id` (so `dore-core` can persist updates to SQLite).
    pub async fn cached_client_id(&self) -> Option<String> {
        self.client_ids.cached().await
    }

    /// Invalidates the cached `client_id` and resets refresh cooldown so the next request re-scrapes.
    pub async fn invalidate_client_id(&self) {
        self.client_ids.invalidate().await;
    }

    /// Downloads and parses an HLS `.m3u8` media playlist, verifying `#EXT-X-MAP` init segments
    /// and rejecting `#EXT-X-KEY` DRM playlists.
    pub async fn fetch_hls_manifest(
        &self,
        manifest_url: &str,
        fallback_container: dore_domain::ContainerHint,
    ) -> Result<ParsedHlsManifest, ProviderError> {
        let resp = self
            .net
            .send_bytes(NetRequest::get(ProviderKind::SoundCloud, manifest_url))
            .await?;
        let text = String::from_utf8_lossy(&resp.body);
        parse_hls_media_playlist(&text, manifest_url, fallback_container)
    }

    fn api_endpoint(&self, path: &str) -> String {
        let base = self.config.api_base_url.trim_end_matches('/');
        if path.starts_with('/') {
            format!("{base}{path}")
        } else {
            format!("{base}/{path}")
        }
    }

    /// Executes an authenticated `client_id` SoundCloud API request, automatically scraping
    /// a fresh `client_id` and retrying **once** if the cached `client_id` yields `401` or `403`.
    async fn send_with_client_id<F>(&self, mut build_req: F) -> Result<NetResponse, ProviderError>
    where
        F: FnMut(&str) -> NetRequest,
    {
        let client_id = self.client_ids.get_or_fetch(&self.net).await?;
        let first_req = build_req(&client_id);

        match self.net.send_bytes(first_req).await {
            Ok(resp) => Ok(resp),
            Err(ProviderError::Unauthorized | ProviderError::StreamExpired) => {
                let refreshed = self
                    .client_ids
                    .refresh_after_auth_error(&self.net, &client_id)
                    .await?;
                let retry_req = build_req(&refreshed);
                self.net.send_bytes(retry_req).await
            }
            Err(other) => Err(other),
        }
    }

    async fn send_json_with_client_id<T, F>(
        &self,
        context: &str,
        mut build_req: F,
    ) -> Result<T, ProviderError>
    where
        T: DeserializeOwned,
        F: FnMut(&str) -> NetRequest,
    {
        let resp = self
            .send_with_client_id(|cid| build_req(cid).defer_circuit_success())
            .await?;
        match serde_json::from_slice::<T>(&resp.body) {
            Ok(parsed) => {
                self.net.record_provider_success(ProviderKind::SoundCloud);
                Ok(parsed)
            }
            Err(err) => {
                let mapped = ProviderError::ApiChanged(format!(
                    "ошибка разбора JSON SoundCloud ({context}): {err}"
                ));
                self.net
                    .record_provider_failure(ProviderKind::SoundCloud, &mapped);
                Err(mapped)
            }
        }
    }
}

#[async_trait]
impl MusicProvider for SoundCloudProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::SoundCloud
    }

    async fn search_tracks(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<UnifiedTrack>, ProviderError> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let endpoint = self.api_endpoint("/search/tracks");
        let limit_str = limit.min(100).to_string();

        let search_dto: ScSearchResponseDto = self
            .send_json_with_client_id("/search/tracks", |cid| {
                NetRequest::get(ProviderKind::SoundCloud, &endpoint).query([
                    ("q", trimmed),
                    ("limit", limit_str.as_str()),
                    ("offset", "0"),
                    ("client_id", cid),
                ])
            })
            .await?;

        Ok(search_dto
            .collection
            .into_iter()
            .filter_map(ScTrackDto::into_unified_track)
            .take(limit)
            .collect())
    }

    async fn get_tracks(&self, native_ids: &[String]) -> Result<Vec<UnifiedTrack>, ProviderError> {
        if native_ids.is_empty() {
            return Ok(Vec::new());
        }

        let endpoint = self.api_endpoint("/tracks");
        let batch_size = self.config.tracks_batch_size.clamp(1, 50);
        let mut by_id: HashMap<String, UnifiedTrack> = HashMap::with_capacity(native_ids.len());

        for chunk in native_ids.chunks(batch_size) {
            let ids_csv = chunk.join(",");
            let dtos: Vec<ScTrackDto> = self
                .send_json_with_client_id("/tracks?ids", |cid| {
                    NetRequest::get(ProviderKind::SoundCloud, &endpoint)
                        .query([("ids", ids_csv.as_str()), ("client_id", cid)])
                })
                .await?;

            for dto in dtos {
                if let Some(track) = dto.into_unified_track() {
                    by_id.insert(track.native_id().to_owned(), track);
                }
            }
        }

        let ordered = native_ids
            .iter()
            .filter_map(|id| by_id.remove(id.trim()))
            .collect();
        Ok(ordered)
    }

    async fn resolve_stream(
        &self,
        native_id: &str,
        quality: QualityPreference,
    ) -> Result<ResolvedStream, ProviderError> {
        let trimmed_id = native_id.trim();
        if trimmed_id.is_empty() {
            return Err(ProviderError::NotFound);
        }

        let track_endpoint = self.api_endpoint(&format!("/tracks/{trimmed_id}"));
        let track_dto: ScTrackDto = self
            .send_json_with_client_id("/tracks/{id}", |cid| {
                NetRequest::get(ProviderKind::SoundCloud, &track_endpoint)
                    .query([("client_id", cid)])
            })
            .await?;

        let transcodings = track_dto.media.map(|m| m.transcodings).unwrap_or_default();

        let candidates = rank_supported_transcodings(
            track_dto.policy.as_deref(),
            track_dto.streamable,
            &transcodings,
            quality,
        )
        .map_err(ProviderError::Unavailable)?;

        let mut last_err: Option<ProviderError> = None;
        for selected in candidates {
            let stream_res: Result<ScStreamUrlDto, ProviderError> = self
                .send_json_with_client_id("transcoding/url", |cid| {
                    NetRequest::get(ProviderKind::SoundCloud, &selected.api_url)
                        .query([("client_id", cid)])
                })
                .await;

            match stream_res {
                Ok(stream_dto) => {
                    if let Some(resolved_url) = stream_dto.url.filter(|u| !u.trim().is_empty()) {
                        let expires_at =
                            Utc::now().checked_add_signed(chrono::Duration::minutes(10));

                        let source = if selected.is_hls {
                            StreamSource::Hls {
                                manifest_url: resolved_url,
                                container: selected.container,
                            }
                        } else {
                            StreamSource::Progressive {
                                url: resolved_url,
                                encryption: None,
                                container: selected.container,
                                content_length: None,
                            }
                        };

                        return Ok(ResolvedStream {
                            source,
                            codec: selected.codec,
                            bitrate_kbps: selected.bitrate_kbps,
                            expires_at,
                            loudness: None,
                        });
                    }

                    tracing::debug!(
                        track_id = trimmed_id,
                        tier = ?selected.tier,
                        "SoundCloud transcoding returned empty stream URL; trying next candidate"
                    );
                    last_err = Some(ProviderError::ApiChanged(
                        "пустой URL потока в ответе SoundCloud".to_owned(),
                    ));
                }
                Err(
                    err @ (ProviderError::Unauthorized
                    | ProviderError::CircuitOpen
                    | ProviderError::RateLimited { .. }),
                ) => return Err(err),
                Err(
                    err @ (ProviderError::NotFound
                    | ProviderError::StreamExpired
                    | ProviderError::ApiChanged(_)),
                ) => {
                    tracing::debug!(
                        track_id = trimmed_id,
                        tier = ?selected.tier,
                        error = %err,
                        "SoundCloud transcoding resolution failed; trying next candidate"
                    );
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }

        Err(last_err.unwrap_or(ProviderError::Unavailable(
            dore_domain::UnavailableReason::Removed,
        )))
    }
}
