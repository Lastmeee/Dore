//! Full Yandex Music provider implementation (`MusicProvider`, `AuthProvider`,
//! `UserLibraryProvider`, `RadioWaveProvider`).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use dore_domain::{
    AccountInfo, AudioCodec, AuthProvider, ImportedPlaylist, LikedSyncSnapshot, MusicProvider,
    PlaylistDiff, PlaylistDiffOp, PlaylistImportProvider, ProviderError, ProviderKind,
    QualityPreference, RadioWaveProvider, RemotePlaylistFull, RemotePlaylistSummary,
    ResolvedStream, SecretToken, StreamEncryption, StreamSource, UnavailableReason, UnifiedTrack,
    UserLibraryProvider, WaveBatch, WaveFeedbackEvent, WaveFeedbackKind, WaveSeed, WaveSession,
    WaveSettings,
};
use dore_net::{Idempotency, NetClient, NetRequest};
use http::{HeaderName, HeaderValue, header::ACCEPT_LANGUAGE};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::RwLock;

use crate::config::YandexProviderConfig;
use crate::crypto::{
    ENCRAW_DEFAULT_IV, build_direct_download_url, decode_encraw_key_hex, sign_get_file_info,
};
use crate::dto::{
    YmAccountStatusResultDto, YmDirectDownloadSpecDto, YmDownloadInfoEntryDto, YmEnvelope,
    YmGetFileInfoResultDto, YmLikesWrapperDto, YmPlaylistDto, YmRevisionOnlyDto,
    YmRotorSessionResultDto, YmRotorTracksResultDto, YmSearchResultDto, YmTrackDto,
    map_yandex_codec, sequence_into_wave_batch,
};

const STATION_SESSION_PREFIX: &str = "station:";
const CLIENT_HEADER_NAME: HeaderName = HeaderName::from_static("x-yandex-music-client");

/// Parsed Yandex Music playlist URL target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YandexPlaylistUrl {
    /// Classic `/users/{owner}/playlists/{kind}` or `/iframe/playlist/{owner}/{kind}` URL.
    UserKind {
        /// Playlist owner login/UID.
        owner: String,
        /// Playlist numeric/string kind.
        kind: String,
    },
    /// Modern `/playlists/{uuid}` share URL (e.g. `lk.xxxx` or UUID).
    ShareUuid(String),
}

/// Parses a Yandex Music playlist URL (`https://music.yandex.ru/users/.../playlists/...`,
/// `https://music.yandex.ru/playlists/...`, or `/iframe/playlist/...`).
#[must_use]
pub fn parse_yandex_playlist_url(raw: &str) -> Option<YandexPlaylistUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = url::Url::parse(&with_scheme).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let is_ym_host = matches!(
        host.as_str(),
        "music.yandex.ru"
            | "www.music.yandex.ru"
            | "music.yandex.com"
            | "music.yandex.by"
            | "music.yandex.kz"
    );
    if !is_ym_host {
        return None;
    }

    let segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();

    match segments.as_slice() {
        ["users", owner, "playlists", kind] if !owner.is_empty() && !kind.is_empty() => {
            Some(YandexPlaylistUrl::UserKind {
                owner: (*owner).to_owned(),
                kind: (*kind).to_owned(),
            })
        }
        ["iframe", "playlist", owner, kind] if !owner.is_empty() && !kind.is_empty() => {
            Some(YandexPlaylistUrl::UserKind {
                owner: (*owner).to_owned(),
                kind: (*kind).to_owned(),
            })
        }
        ["playlists", uuid] if !uuid.is_empty() => {
            Some(YandexPlaylistUrl::ShareUuid((*uuid).to_owned()))
        }
        _ => None,
    }
}

#[derive(Debug, Default, Clone)]
struct AuthState {
    token: Option<SecretToken>,
    account: Option<AccountInfo>,
}

/// Yandex Music provider supporting token authentication, catalog search & batch lookup,
/// lossless (`flac` / `encraw`) + lossy stream resolution with automatic fallback,
/// revision-synced likes & playlists, and Rotor ("Моя волна") sessions.
#[derive(Debug, Clone)]
pub struct YandexMusicProvider {
    net: NetClient,
    config: YandexProviderConfig,
    auth: Arc<RwLock<AuthState>>,
}

impl YandexMusicProvider {
    /// Creates an unauthenticated [`YandexMusicProvider`].
    #[must_use]
    pub fn new(net: NetClient, config: YandexProviderConfig) -> Self {
        Self {
            net,
            config,
            auth: Arc::new(RwLock::new(AuthState::default())),
        }
    }

    /// Creates a [`YandexMusicProvider`] pre-loaded with an existing `SecretToken`
    /// (e.g. from OS keyring or CLI manual token input).
    #[must_use]
    pub fn with_token(net: NetClient, config: YandexProviderConfig, token: SecretToken) -> Self {
        Self {
            net,
            config,
            auth: Arc::new(RwLock::new(AuthState {
                token: Some(token),
                account: None,
            })),
        }
    }

    /// Returns the currently cached [`AccountInfo`], if `validate_token` / `set_token` has succeeded.
    pub async fn cached_account(&self) -> Option<AccountInfo> {
        self.auth.read().await.account.clone()
    }

    fn endpoint(&self, path: &str) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if path.starts_with('/') {
            format!("{base}{path}")
        } else {
            format!("{base}/{path}")
        }
    }

    async fn current_token(&self) -> Option<SecretToken> {
        self.auth.read().await.token.clone()
    }

    async fn require_token(&self) -> Result<SecretToken, ProviderError> {
        self.current_token()
            .await
            .ok_or(ProviderError::Unauthorized)
    }

    async fn ensure_account(&self) -> Result<(SecretToken, AccountInfo), ProviderError> {
        {
            let guard = self.auth.read().await;
            if let (Some(tok), Some(acc)) = (&guard.token, &guard.account) {
                return Ok((tok.clone(), acc.clone()));
            }
        }
        let acc = self.validate_token().await?;
        let tok = self.require_token().await?;
        Ok((tok, acc))
    }

    fn decorate_request(&self, mut req: NetRequest, token: Option<SecretToken>) -> NetRequest {
        if let Ok(client_val) = HeaderValue::from_str(&self.config.client_header) {
            req = req.header(CLIENT_HEADER_NAME, client_val);
        }
        if let Ok(lang_val) = HeaderValue::from_str(&self.config.accept_language) {
            req = req.header(ACCEPT_LANGUAGE, lang_val);
        }
        if let Some(tok) = token {
            req = req.oauth_token(tok);
        }
        req
    }

    async fn send_envelope<T: DeserializeOwned>(
        &self,
        req: NetRequest,
        token: Option<SecretToken>,
        context: &str,
    ) -> Result<T, ProviderError> {
        let decorated = self.decorate_request(req, token);
        let resp = match self.net.send_bytes(decorated).await {
            Ok(r) => r,
            Err(err) => return Err(self.normalize_http_error(err).await),
        };

        let envelope: YmEnvelope<T> = parse_envelope_tolerant(&resp.body, context)?;
        envelope.into_result(context)
    }

    async fn normalize_http_error(&self, err: ProviderError) -> ProviderError {
        if matches!(err, ProviderError::Unauthorized) {
            let mut guard = self.auth.write().await;
            guard.account = None;
            return err;
        }

        if let ProviderError::ServerError {
            status: 400 | 409 | 412,
            ref message,
        } = err
            && message.to_ascii_lowercase().contains("wrong-revision")
        {
            return ProviderError::RevisionConflict {
                server_revision: None,
            };
        }

        err
    }

    async fn resolve_via_get_file_info(
        &self,
        track_id: &str,
        quality_param: &str,
        codecs_csv: &str,
        token: Option<SecretToken>,
    ) -> Result<ResolvedStream, ProviderError> {
        let ts = Utc::now().timestamp();
        let transports_csv = "encraw,raw";
        let sign = sign_get_file_info(
            &self.config.file_info_hmac_key,
            ts,
            track_id,
            quality_param,
            codecs_csv,
            transports_csv,
        )?;

        let req = NetRequest::get(ProviderKind::Yandex, self.endpoint("/get-file-info")).query([
            ("ts", ts.to_string()),
            ("trackId", track_id.to_owned()),
            ("quality", quality_param.to_owned()),
            ("codecs", codecs_csv.to_owned()),
            ("transports", transports_csv.to_owned()),
            ("sign", sign),
        ]);

        let result: YmGetFileInfoResultDto =
            self.send_envelope(req, token, "/get-file-info").await?;

        let info = result.download_info.ok_or_else(|| {
            ProviderError::ApiChanged("отсутствует downloadInfo в /get-file-info".to_owned())
        })?;

        let url = info
            .url
            .filter(|u| !u.trim().is_empty())
            .or_else(|| info.urls.into_iter().find(|u| !u.trim().is_empty()))
            .ok_or_else(|| {
                ProviderError::ApiChanged("пустой URL потока в /get-file-info".to_owned())
            })?;

        let raw_codec = info.codec.as_deref().unwrap_or("mp3");
        let (codec, container) = map_yandex_codec(raw_codec).ok_or_else(|| {
            ProviderError::ApiChanged(format!("неподдерживаемый кодек '{raw_codec}'"))
        })?;

        let transport = info.transport.as_deref().unwrap_or("raw");
        let encryption = if transport.eq_ignore_ascii_case("encraw") {
            let key_hex = info.key.as_deref().ok_or_else(|| {
                ProviderError::ApiChanged("transport=encraw без поля key".to_owned())
            })?;
            let key = decode_encraw_key_hex(key_hex)?;
            Some(StreamEncryption::Aes128Ctr {
                key,
                iv: ENCRAW_DEFAULT_IV,
            })
        } else {
            None
        };

        let expires_at = Utc::now().checked_add_signed(chrono::Duration::minutes(5));

        Ok(ResolvedStream {
            source: StreamSource::Progressive {
                url,
                encryption,
                container,
                content_length: None,
            },
            codec,
            bitrate_kbps: info.bitrate.filter(|&b| b > 0),
            expires_at,
            loudness: None,
        })
    }

    async fn resolve_via_classic_download_info(
        &self,
        track_id: &str,
        quality: QualityPreference,
        token: Option<SecretToken>,
    ) -> Result<ResolvedStream, ProviderError> {
        let path = format!("/tracks/{track_id}/download-info");
        let req = NetRequest::get(ProviderKind::Yandex, self.endpoint(&path));
        let entries: Vec<YmDownloadInfoEntryDto> =
            self.send_envelope(req, token.clone(), &path).await?;

        if entries.is_empty() {
            return Err(ProviderError::Unavailable(UnavailableReason::Removed));
        }

        let supported_non_preview: Vec<&YmDownloadInfoEntryDto> = entries
            .iter()
            .filter(|e| !e.preview && map_yandex_codec(&e.codec).is_some())
            .collect();

        if supported_non_preview.is_empty() {
            if entries.iter().any(|e| e.preview) {
                return Err(ProviderError::Unavailable(UnavailableReason::PreviewOnly));
            }
            return Err(ProviderError::ApiChanged(
                "нет поддерживаемых кодеков в download-info".to_owned(),
            ));
        }

        let chosen = select_classic_download_entry(&supported_non_preview, quality)
            .ok_or(ProviderError::Unavailable(UnavailableReason::Removed))?;

        let (codec, container) = map_yandex_codec(&chosen.codec).ok_or_else(|| {
            ProviderError::ApiChanged(format!("неподдерживаемый кодек '{}'", chosen.codec))
        })?;

        let descriptor_url = if chosen.download_info_url.contains('?') {
            format!("{}&format=json", chosen.download_info_url)
        } else {
            format!("{}?format=json", chosen.download_info_url)
        };

        let spec_req =
            self.decorate_request(NetRequest::get(ProviderKind::Yandex, descriptor_url), token);
        let spec_resp = self.net.send_bytes(spec_req).await?;
        let raw_text = String::from_utf8_lossy(&spec_resp.body);

        let spec = serde_json::from_slice::<YmDirectDownloadSpecDto>(&spec_resp.body)
            .ok()
            .filter(YmDirectDownloadSpecDto::is_complete)
            .or_else(|| YmDirectDownloadSpecDto::from_xml(&raw_text))
            .filter(YmDirectDownloadSpecDto::is_complete)
            .ok_or_else(|| {
                ProviderError::ApiChanged(
                    "не удалось разобрать параметры прямой ссылки download-info".to_owned(),
                )
            })?;

        let codec_slug = match codec {
            AudioCodec::AacLc => "aac",
            AudioCodec::Flac => "flac",
            AudioCodec::Mp3 | AudioCodec::Opus | AudioCodec::Vorbis => "mp3",
        };
        let direct_url = build_direct_download_url(
            &self.config.download_info_salt,
            &spec.host,
            &spec.path,
            &spec.ts,
            &spec.s,
            codec_slug,
        );

        let expires_at = Utc::now().checked_add_signed(chrono::Duration::minutes(5));

        Ok(ResolvedStream {
            source: StreamSource::Progressive {
                url: direct_url,
                encryption: None,
                container,
                content_length: None,
            },
            codec,
            bitrate_kbps: Some(chosen.bitrate_in_kbps).filter(|&b| b > 0),
            expires_at,
            loudness: None,
        })
    }

    async fn start_wave_via_station_fallback(
        &self,
        station_id: &str,
        token: SecretToken,
    ) -> Result<WaveSession, ProviderError> {
        let batch = self.fetch_station_batch(station_id, &[], token).await?;
        Ok(WaveSession {
            session_id: format!("{STATION_SESSION_PREFIX}{station_id}"),
            station_id: station_id.to_owned(),
            initial_batch: batch,
        })
    }

    async fn fetch_station_batch(
        &self,
        station_id: &str,
        recent_queue: &[String],
        token: SecretToken,
    ) -> Result<WaveBatch, ProviderError> {
        let path = format!("/rotor/station/{station_id}/tracks");
        let mut pairs = vec![("settings2".to_owned(), "true".to_owned())];
        if !recent_queue.is_empty() {
            pairs.push(("queue".to_owned(), recent_queue.join(",")));
        }
        let req = NetRequest::get(ProviderKind::Yandex, self.endpoint(&path)).query(pairs);
        let result: YmRotorTracksResultDto = self.send_envelope(req, Some(token), &path).await?;

        Ok(sequence_into_wave_batch(
            result.batch_id,
            result.sequence,
            &self.config.artwork_size,
        ))
    }
}

/// Parses a Yandex Music JSON envelope via `serde_json::Value` so duplicate object keys
/// (e.g. duplicate `albums` fields returned by `/search`) are deduplicated (last-wins)
/// instead of failing with `duplicate field`.
fn parse_envelope_tolerant<T: DeserializeOwned>(
    body: &[u8],
    context: &str,
) -> Result<YmEnvelope<T>, ProviderError> {
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|err| {
        ProviderError::ApiChanged(format!("ошибка разбора JSON ({context}): {err}"))
    })?;
    serde_json::from_value(value)
        .map_err(|err| ProviderError::ApiChanged(format!("ошибка разбора JSON ({context}): {err}")))
}

fn select_classic_download_entry<'a>(
    candidates: &[&'a YmDownloadInfoEntryDto],
    quality: QualityPreference,
) -> Option<&'a YmDownloadInfoEntryDto> {
    match quality {
        QualityPreference::Economy => candidates
            .iter()
            .copied()
            .filter(|e| e.bitrate_in_kbps <= 192)
            .max_by_key(|e| (e.bitrate_in_kbps, codec_rank(&e.codec)))
            .or_else(|| candidates.iter().copied().min_by_key(|e| e.bitrate_in_kbps)),
        QualityPreference::Lossless | QualityPreference::High => candidates
            .iter()
            .copied()
            .max_by_key(|e| (e.bitrate_in_kbps, codec_rank(&e.codec))),
    }
}

fn codec_rank(raw_codec: &str) -> u8 {
    match raw_codec.to_ascii_lowercase().as_str() {
        "flac" | "flac-mp4" => 3,
        "aac" | "aac-mp4" => 2,
        "mp3" => 1,
        _ => 0,
    }
}

fn strip_album_suffix(native_id: &str) -> &str {
    native_id
        .split_once(':')
        .map_or(native_id, |(track_id, _)| track_id)
}

fn build_seed_list(seeds: &[WaveSeed], settings: &WaveSettings) -> Vec<String> {
    let mut out: Vec<String> = if seeds.is_empty() {
        vec![WaveSeed::OnYourWave.as_rotor_tag().into_owned()]
    } else {
        seeds
            .iter()
            .map(|s| s.as_rotor_tag().into_owned())
            .collect()
    };

    if let Some(div) = &settings.diversity
        && !div.trim().is_empty()
    {
        out.push(format!("settingDiversity:{div}"));
    }
    if let Some(mood) = &settings.mood_energy
        && !mood.trim().is_empty()
    {
        out.push(format!("settingMoodEnergy:{mood}"));
    }
    if let Some(lang) = &settings.language
        && !lang.trim().is_empty()
    {
        out.push(format!("settingLanguage:{lang}"));
    }

    out
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RotorNewSessionBody {
    seeds: Vec<String>,
    include_tracks_in_response: bool,
    include_wave_model: bool,
}

#[derive(Debug, Serialize)]
struct RotorSessionTracksBody<'a> {
    queue: &'a [String],
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RotorSessionFeedbackBody<'a> {
    event: RotorFeedbackEventBody<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch_id: Option<&'a str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RotorFeedbackEventBody<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    timestamp: String,
    from: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    track_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_played_seconds: Option<f64>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum YmPlaylistDiffWireOp<'a> {
    Insert {
        at: usize,
        tracks: Vec<YmPlaylistDiffTrackWire<'a>>,
    },
    Delete {
        from: usize,
        to: usize,
        tracks: Vec<YmPlaylistDiffTrackWire<'a>>,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct YmPlaylistDiffTrackWire<'a> {
    id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    album_id: Option<&'a str>,
}

// ---------------------------------------------------------------------------
// Trait Implementations
// ---------------------------------------------------------------------------

#[async_trait]
impl AuthProvider for YandexMusicProvider {
    async fn validate_token(&self) -> Result<AccountInfo, ProviderError> {
        let token = self.require_token().await?;
        let req = NetRequest::get(ProviderKind::Yandex, self.endpoint("/account/status"));
        let dto: YmAccountStatusResultDto = self
            .send_envelope(req, Some(token), "/account/status")
            .await?;

        let info = dto.into_account_info()?;
        {
            let mut guard = self.auth.write().await;
            guard.account = Some(info.clone());
        }
        Ok(info)
    }

    async fn set_token(&self, token: SecretToken) -> Result<AccountInfo, ProviderError> {
        {
            let mut guard = self.auth.write().await;
            guard.token = Some(token);
            guard.account = None;
        }
        match self.validate_token().await {
            Ok(info) => Ok(info),
            Err(err) => {
                if matches!(err, ProviderError::Unauthorized) {
                    let mut guard = self.auth.write().await;
                    guard.token = None;
                    guard.account = None;
                }
                Err(err)
            }
        }
    }

    async fn logout(&self) -> Result<(), ProviderError> {
        let mut guard = self.auth.write().await;
        guard.token = None;
        guard.account = None;
        Ok(())
    }
}

#[async_trait]
impl MusicProvider for YandexMusicProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Yandex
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

        let token = self.current_token().await;
        let req = NetRequest::get(ProviderKind::Yandex, self.endpoint("/search")).query([
            ("text", trimmed),
            ("type", "track"),
            ("page", "0"),
            ("nocorrect", "false"),
        ]);

        let search_dto: YmSearchResultDto = self.send_envelope(req, token, "/search").await?;
        let tracks = search_dto
            .tracks
            .map(|b| b.results)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|dto| dto.into_unified_track(&self.config.artwork_size))
            .take(limit)
            .collect();

        Ok(tracks)
    }

    async fn get_tracks(&self, native_ids: &[String]) -> Result<Vec<UnifiedTrack>, ProviderError> {
        if native_ids.is_empty() {
            return Ok(Vec::new());
        }

        let token = self.current_token().await;
        let batch_size = self.config.tracks_batch_size.max(1);
        let mut collected = Vec::with_capacity(native_ids.len());

        for chunk in native_ids.chunks(batch_size) {
            let joined = chunk.join(",");
            let req = NetRequest::post(ProviderKind::Yandex, self.endpoint("/tracks"))
                .form([("track-ids", joined)])
                .idempotency(Idempotency::Idempotent);

            let dtos: Vec<YmTrackDto> = self
                .send_envelope(req, token.clone(), "POST /tracks")
                .await?;

            for dto in dtos {
                if let Some(track) = dto.into_unified_track(&self.config.artwork_size) {
                    collected.push(track);
                }
            }
        }

        Ok(collected)
    }

    async fn resolve_stream(
        &self,
        native_id: &str,
        quality: QualityPreference,
    ) -> Result<ResolvedStream, ProviderError> {
        let track_id = strip_album_suffix(native_id.trim());
        if track_id.is_empty() {
            return Err(ProviderError::NotFound);
        }

        let (token, has_plus) = {
            let guard = self.auth.read().await;
            (
                guard.token.clone(),
                guard.account.as_ref().map(|acc| acc.has_plus),
            )
        };

        // Without active Yandex Plus, lossless automatically degrades to High (architecture section 7.1).
        let effective_quality = if quality == QualityPreference::Lossless && has_plus == Some(false)
        {
            QualityPreference::High
        } else {
            quality
        };

        let lossless_codecs = if self.config.allow_flac_mp4 {
            "flac,flac-mp4,aac,mp3"
        } else {
            "flac,aac,mp3"
        };

        // Step 1: Try modern HMAC-signed `/get-file-info` with quality fallback steps
        let steps: &[(&str, &str)] = match effective_quality {
            QualityPreference::Lossless => &[("lossless", lossless_codecs), ("hq", "aac,mp3")],
            QualityPreference::High => &[("hq", "aac,mp3")],
            QualityPreference::Economy => &[("nq", "aac,mp3")],
        };

        for (q_param, codecs_csv) in steps {
            match self
                .resolve_via_get_file_info(track_id, q_param, codecs_csv, token.clone())
                .await
            {
                Ok(stream) => return Ok(stream),
                Err(
                    err @ (ProviderError::Unauthorized
                    | ProviderError::CircuitOpen
                    | ProviderError::RateLimited { .. }),
                ) => return Err(err),
                Err(err) => {
                    tracing::debug!(
                        track_id,
                        quality = *q_param,
                        error = %err,
                        "get-file-info step failed; falling back to next quality step"
                    );
                }
            }
        }

        // Step 2: Final fallback to classic `/tracks/{id}/download-info`
        self.resolve_via_classic_download_info(track_id, effective_quality, token)
            .await
    }
}

#[async_trait]
impl UserLibraryProvider for YandexMusicProvider {
    async fn fetch_liked_tracks(
        &self,
        since_revision: Option<u64>,
    ) -> Result<LikedSyncSnapshot, ProviderError> {
        let (token, account) = self.ensure_account().await?;
        let path = format!("/users/{}/likes/tracks", account.uid);
        let req = NetRequest::get(ProviderKind::Yandex, self.endpoint(&path));
        let wrapper: YmLikesWrapperDto = self.send_envelope(req, Some(token), &path).await?;

        let library = wrapper.library.ok_or_else(|| {
            ProviderError::ApiChanged("отсутствует поле library в likes/tracks".to_owned())
        })?;

        if since_revision == Some(library.revision) {
            return Ok(LikedSyncSnapshot::Unchanged {
                revision: library.revision,
            });
        }

        let entries = library
            .tracks
            .into_iter()
            .filter_map(crate::dto::YmLikedShortTrackDto::into_entry)
            .collect();

        Ok(LikedSyncSnapshot::Updated {
            revision: library.revision,
            entries,
        })
    }

    async fn set_tracks_liked(
        &self,
        native_ids: &[String],
        liked: bool,
    ) -> Result<u64, ProviderError> {
        let (token, account) = self.ensure_account().await?;
        if native_ids.is_empty() {
            let snap = self.fetch_liked_tracks(None).await?;
            return Ok(match snap {
                LikedSyncSnapshot::Unchanged { revision }
                | LikedSyncSnapshot::Updated { revision, .. } => revision,
            });
        }

        let action = if liked { "add-multiple" } else { "remove" };
        let path = format!("/users/{}/likes/tracks/{action}", account.uid);
        let joined = native_ids.join(",");
        let req = NetRequest::post(ProviderKind::Yandex, self.endpoint(&path))
            .form([("track-ids", joined)])
            .idempotency(Idempotency::Idempotent);

        let rev_dto: YmRevisionOnlyDto = self.send_envelope(req, Some(token), &path).await?;
        if let Some(rev) = rev_dto.revision {
            return Ok(rev);
        }

        let snap = self.fetch_liked_tracks(None).await?;
        Ok(match snap {
            LikedSyncSnapshot::Unchanged { revision }
            | LikedSyncSnapshot::Updated { revision, .. } => revision,
        })
    }

    async fn fetch_user_playlists(&self) -> Result<Vec<RemotePlaylistSummary>, ProviderError> {
        let (token, account) = self.ensure_account().await?;
        let path = format!("/users/{}/playlists/list", account.uid);
        let req = NetRequest::get(ProviderKind::Yandex, self.endpoint(&path));
        let dtos: Vec<YmPlaylistDto> = self.send_envelope(req, Some(token), &path).await?;

        Ok(dtos
            .iter()
            .filter_map(|p| p.to_summary(&self.config.artwork_size))
            .collect())
    }

    async fn fetch_playlist(
        &self,
        playlist_kind: &str,
    ) -> Result<RemotePlaylistFull, ProviderError> {
        let (token, account) = self.ensure_account().await?;
        let path = format!("/users/{}/playlists/{playlist_kind}", account.uid);
        let req = NetRequest::get(ProviderKind::Yandex, self.endpoint(&path));
        let dto: YmPlaylistDto = self.send_envelope(req, Some(token), &path).await?;
        self.hydrate_playlist_dto(dto).await
    }

    async fn change_playlist(
        &self,
        playlist_kind: &str,
        base_revision: u64,
        diff: PlaylistDiff,
    ) -> Result<u64, ProviderError> {
        let (token, account) = self.ensure_account().await?;
        if diff.is_empty() {
            return Ok(base_revision);
        }

        let wire_ops: Vec<YmPlaylistDiffWireOp<'_>> = diff
            .operations
            .iter()
            .map(|op| match op {
                PlaylistDiffOp::Insert { at, tracks } => YmPlaylistDiffWireOp::Insert {
                    at: *at,
                    tracks: tracks
                        .iter()
                        .map(|t| YmPlaylistDiffTrackWire {
                            id: strip_album_suffix(&t.native_id),
                            album_id: t.album_id.as_deref(),
                        })
                        .collect(),
                },
                PlaylistDiffOp::Delete { from, to, tracks } => YmPlaylistDiffWireOp::Delete {
                    from: *from,
                    to: *to,
                    tracks: tracks
                        .iter()
                        .map(|t| YmPlaylistDiffTrackWire {
                            id: strip_album_suffix(&t.native_id),
                            album_id: t.album_id.as_deref(),
                        })
                        .collect(),
                },
            })
            .collect();

        let diff_json = serde_json::to_string(&wire_ops)
            .map_err(|err| ProviderError::Network(format!("ошибка сериализации diff: {err}")))?;

        let path = format!(
            "/users/{}/playlists/{playlist_kind}/change-relative",
            account.uid
        );
        let req = NetRequest::post(ProviderKind::Yandex, self.endpoint(&path))
            .form([("diff", diff_json), ("revision", base_revision.to_string())])
            .idempotency(Idempotency::NonIdempotent);

        let updated: YmPlaylistDto = self.send_envelope(req, Some(token), &path).await?;
        updated.revision.ok_or_else(|| {
            ProviderError::ApiChanged("сервер не вернул новую ревизию плейлиста".to_owned())
        })
    }
}

#[async_trait]
impl RadioWaveProvider for YandexMusicProvider {
    async fn start_wave(
        &self,
        seeds: &[WaveSeed],
        settings: &WaveSettings,
    ) -> Result<WaveSession, ProviderError> {
        let token = self.require_token().await?;
        let seed_strings = build_seed_list(seeds, settings);
        let primary_station = seeds
            .first()
            .map(|s| s.as_rotor_tag().into_owned())
            .unwrap_or_else(|| "user:onyourwave".to_owned());

        let body = RotorNewSessionBody {
            seeds: seed_strings,
            include_tracks_in_response: true,
            include_wave_model: true,
        };

        let req = NetRequest::post(ProviderKind::Yandex, self.endpoint("/rotor/session/new"))
            .json_body(&body)?
            .idempotency(Idempotency::Idempotent);

        match self
            .send_envelope::<YmRotorSessionResultDto>(
                req,
                Some(token.clone()),
                "/rotor/session/new",
            )
            .await
        {
            Ok(session_dto) => {
                let session_id = session_dto.radio_session_id.ok_or_else(|| {
                    ProviderError::ApiChanged(
                        "отсутствует radioSessionId в /rotor/session/new".to_owned(),
                    )
                })?;
                let initial_batch = sequence_into_wave_batch(
                    session_dto.batch_id,
                    session_dto.sequence,
                    &self.config.artwork_size,
                );
                Ok(WaveSession {
                    session_id,
                    station_id: primary_station,
                    initial_batch,
                })
            }
            Err(
                ProviderError::NotFound
                | ProviderError::ServerError {
                    status: 404 | 405, ..
                },
            ) => {
                tracing::info!(
                    station = %primary_station,
                    "Rotor session endpoint unavailable; falling back to station protocol"
                );
                self.start_wave_via_station_fallback(&primary_station, token)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn next_batch(
        &self,
        session: &WaveSession,
        recent_queue: &[String],
    ) -> Result<WaveBatch, ProviderError> {
        let token = self.require_token().await?;

        if let Some(station_id) = session.session_id.strip_prefix(STATION_SESSION_PREFIX) {
            return self
                .fetch_station_batch(station_id, recent_queue, token)
                .await;
        }

        let path = format!("/rotor/session/{}/tracks", session.session_id);
        let body = RotorSessionTracksBody {
            queue: recent_queue,
        };
        let req = NetRequest::post(ProviderKind::Yandex, self.endpoint(&path))
            .json_body(&body)?
            .idempotency(Idempotency::Idempotent);

        let result: YmRotorTracksResultDto = self.send_envelope(req, Some(token), &path).await?;
        Ok(sequence_into_wave_batch(
            result.batch_id,
            result.sequence,
            &self.config.artwork_size,
        ))
    }

    async fn send_feedback(
        &self,
        session: &WaveSession,
        event: WaveFeedbackEvent,
    ) -> Result<(), ProviderError> {
        let token = self.require_token().await?;

        let (event_type, track_id, batch_id, played_secs) = match &event.kind {
            WaveFeedbackKind::RadioStarted => ("radioStarted", None, None, None),
            WaveFeedbackKind::TrackStarted { track_id, batch_id } => (
                "trackStarted",
                Some(track_id.as_str()),
                Some(batch_id.as_str()),
                None,
            ),
            WaveFeedbackKind::TrackFinished {
                track_id,
                batch_id,
                total_played,
            } => (
                "trackFinished",
                Some(track_id.as_str()),
                Some(batch_id.as_str()),
                Some(total_played.as_secs_f64()),
            ),
            WaveFeedbackKind::Skip {
                track_id,
                batch_id,
                total_played,
            } => (
                "skip",
                Some(track_id.as_str()),
                Some(batch_id.as_str()),
                Some(total_played.as_secs_f64()),
            ),
            WaveFeedbackKind::Like { track_id, batch_id } => (
                "like",
                Some(track_id.as_str()),
                Some(batch_id.as_str()),
                None,
            ),
            WaveFeedbackKind::Dislike { track_id, batch_id } => (
                "dislike",
                Some(track_id.as_str()),
                Some(batch_id.as_str()),
                None,
            ),
        };

        let event_wire = RotorFeedbackEventBody {
            event_type,
            timestamp: event.timestamp.to_rfc3339(),
            from: &event.from,
            track_id,
            total_played_seconds: played_secs,
        };

        if let Some(station_id) = session.session_id.strip_prefix(STATION_SESSION_PREFIX) {
            let path = format!("/rotor/station/{station_id}/feedback");
            let mut req = NetRequest::post(ProviderKind::Yandex, self.endpoint(&path));
            if let Some(bid) = batch_id {
                req = req.query([("batch-id", bid)]);
            }
            req = req
                .json_body(&event_wire)?
                .idempotency(Idempotency::NonIdempotent);
            let decorated = self.decorate_request(req, Some(token));
            let _ = self.net.send_bytes(decorated).await?;
            return Ok(());
        }

        let path = format!("/rotor/session/{}/feedback", session.session_id);
        let payload = RotorSessionFeedbackBody {
            event: event_wire,
            batch_id,
        };
        let req = NetRequest::post(ProviderKind::Yandex, self.endpoint(&path))
            .json_body(&payload)?
            .idempotency(Idempotency::NonIdempotent);

        let decorated = self.decorate_request(req, Some(token));
        let _ = self.net.send_bytes(decorated).await?;
        Ok(())
    }
}

impl YandexMusicProvider {
    async fn hydrate_playlist_dto(
        &self,
        dto: YmPlaylistDto,
    ) -> Result<RemotePlaylistFull, ProviderError> {
        let summary = dto.to_summary(&self.config.artwork_size).ok_or_else(|| {
            ProviderError::ApiChanged("некорректный заголовок плейлиста".to_owned())
        })?;

        let mut resolved_slots: Vec<Option<UnifiedTrack>> = Vec::with_capacity(dto.tracks.len());
        let mut missing_ids: Vec<(usize, String)> = Vec::new();

        for (idx, slot) in dto.tracks.into_iter().enumerate() {
            if let Some(track_dto) = slot.track
                && let Some(unified) = track_dto.into_unified_track(&self.config.artwork_size)
            {
                resolved_slots.push(Some(unified));
                continue;
            }

            resolved_slots.push(None);
            if let Some(id_str) = slot.id.and_then(|id| id.as_non_empty_string()) {
                let composite = match slot.album_id.and_then(|aid| aid.as_non_empty_string()) {
                    Some(aid) => format!("{id_str}:{aid}"),
                    None => id_str,
                };
                missing_ids.push((idx, composite));
            }
        }

        if !missing_ids.is_empty() {
            let ids_only: Vec<String> = missing_ids.iter().map(|(_, id)| id.clone()).collect();
            let hydrated = self.get_tracks(&ids_only).await?;
            let mut by_bare_id: HashMap<String, UnifiedTrack> = hydrated
                .into_iter()
                .map(|t| (strip_album_suffix(t.native_id()).to_owned(), t))
                .collect();

            for (slot_idx, composite_id) in missing_ids {
                let bare = strip_album_suffix(&composite_id);
                if let Some(track) = by_bare_id.remove(bare)
                    && let Some(slot_ref) = resolved_slots.get_mut(slot_idx)
                {
                    *slot_ref = Some(track);
                }
            }
        }

        let tracks = resolved_slots.into_iter().flatten().collect();
        Ok(RemotePlaylistFull { summary, tracks })
    }
}

#[async_trait]
impl PlaylistImportProvider for YandexMusicProvider {
    async fn fetch_playlist_by_url(&self, url: &str) -> Result<ImportedPlaylist, ProviderError> {
        let target = parse_yandex_playlist_url(url).ok_or_else(|| {
            ProviderError::ApiChanged("Некорректная ссылка на плейлист Яндекс Музыки".to_owned())
        })?;

        let path = match target {
            YandexPlaylistUrl::UserKind { owner, kind } => {
                format!("/users/{owner}/playlists/{kind}")
            }
            YandexPlaylistUrl::ShareUuid(uuid) => format!("/playlist/{uuid}"),
        };

        let token = self.current_token().await;
        let req = NetRequest::get(ProviderKind::Yandex, self.endpoint(&path));
        let dto: YmPlaylistDto = self.send_envelope(req, token, &path).await?;
        let full = self.hydrate_playlist_dto(dto).await?;
        let cover_url = full
            .summary
            .cover_url
            .or_else(|| full.tracks.first().and_then(|t| t.artwork_url.clone()));

        Ok(ImportedPlaylist {
            source_provider: ProviderKind::Yandex,
            source_url: url.trim().to_owned(),
            title: full.summary.title,
            description: full.summary.description,
            cover_url,
            tracks: full.tracks,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_yandex_playlist_url_variants() {
        assert_eq!(
            parse_yandex_playlist_url("https://music.yandex.ru/users/yamusic-daily/playlists/1003?utm_source=share"),
            Some(YandexPlaylistUrl::UserKind {
                owner: "yamusic-daily".to_owned(),
                kind: "1003".to_owned(),
            })
        );
        assert_eq!(
            parse_yandex_playlist_url("music.yandex.by/iframe/playlist/alice/42/"),
            Some(YandexPlaylistUrl::UserKind {
                owner: "alice".to_owned(),
                kind: "42".to_owned(),
            })
        );
        assert_eq!(
            parse_yandex_playlist_url("https://music.yandex.ru/playlists/lk.8c2e1b44-1234-5678"),
            Some(YandexPlaylistUrl::ShareUuid("lk.8c2e1b44-1234-5678".to_owned()))
        );
        assert_eq!(parse_yandex_playlist_url("https://soundcloud.com/a/sets/b"), None);
        assert_eq!(parse_yandex_playlist_url("https://music.yandex.ru/album/123"), None);
    }
}
